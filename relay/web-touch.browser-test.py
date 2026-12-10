#!/usr/bin/env python3
"""Issue #814 touch targets and gestures in isolated local Chromium fixtures.

Run: python relay/web-touch.browser-test.py
No daemon, provider, or network service is used. Mobile emulation is not a physical-device test.
"""
import functools
import http.server
import pathlib
import threading

from playwright.sync_api import sync_playwright

from browser_fixture import chromium_executable

ROOT = pathlib.Path(__file__).resolve().parent


class QuietHandler(http.server.SimpleHTTPRequestHandler):
    def log_message(self, *_):
        pass


def expose(route):
    source = (ROOT / "web/app.js").read_text()
    end = source.rfind("\n})();")
    assert end > 0
    hook = r'''
    window.__touch814={S,renderChrome,renderSessions,openSidebar,closeSidebar,messageBody,codeBlock,h};
    act=async()=>[];request=async()=>[];
    '''
    route.fulfill(status=200, content_type="text/javascript", body=source[:end] + hook + source[end:])


def check(value, message):
    assert value, message
    print("PASS", message, flush=True)


def check_empty_composer_hit_area(page, orientation):
    page.wait_for_function("orientation=>matchMedia(`(orientation: ${orientation})`).matches", arg=orientation)
    hit_area = page.locator("#composer textarea").evaluate("""input=>{
      const {x,y,width,height}=input.getBoundingClientRect();
      const centerX=x+width/2,centerY=y+height/2;
      const hits=[-21.5,21.5].every(dx=>[-21.5,21.5].every(dy=>
        document.elementFromPoint(centerX+dx,centerY+dy)===input));
      return {width,height,hits,empty:input.value===""};
    }""")
    check(hit_area["empty"] and hit_area["width"] >= 44 and hit_area["height"] >= 44 and hit_area["hits"],
          f"empty composer has a hittable 44x44px square in {orientation}: {hit_area}")


def install_fixture(page, mobile):
    page.add_init_script("""(() => {
      window.__touchCopies=[];
      Object.defineProperty(navigator,'clipboard',{configurable:true,value:{writeText(text){window.__touchCopies.push(text);return Promise.resolve();}}});
    })();""")
    page.route("**/app.js*", expose)
    page.goto(f"http://127.0.0.1:{server.server_port}/")
    page.wait_for_function("!!window.__touch814")
    page.evaluate("""(mobile)=>{
      const d=__touch814;
      d.S.view='chat';d.S.current='touch-fixture';d.S.local=true;d.S.channel={local:true};
      d.S.ws={readyState:1};d.S.daemonOnline=true;d.S.messages=[];
      d.S.sessions=mobile?Array.from({length:24},(_,i)=>({
        id:i===0?'touch-fixture':`touch-session-${i+1}`,name:`Touch session ${i+1}`,
        updated_at:new Date(1700000000000-i*1000).toISOString(),message_count:1,
        pinned:i===0,archived:false,tags:[],last_run_status:null,
      })):[];
      d.S.running=new Set();d.S.marked=new Set();
      document.querySelector('#pair').classList.add('hidden');
      document.querySelector('#app').classList.remove('hidden');
      d.renderChrome();
      d.renderSessions();
      const message=d.messageBody({id:'touch-fixture-message',role:'assistant',content:'Touch fixture message text selection',meta:'{}',seq:1},node=>{
        node.append(d.h('div',{class:'bubble'},'Touch fixture message text selection'));
      });
      message.id='touch-message';
      message.querySelector('.msg-menu').id='touch-message-menu';
      if(mobile){
        const filler=document.createElement('div');filler.id='scroll-fixture';
        filler.style.height='1200px';filler.textContent='Long transcript content for vertical scrolling.';
        message.querySelector('.bubble').append(filler);
      }
      const codeText=mobile?"const fixture = 'copied'; "+"x".repeat(160):"const fixture = 'copied';";
      window.__touchCode=codeText;
      const samples=document.createElement('div');samples.id='touch-controls';
      samples.innerHTML='<button class="btn small" id="touch-small" type="button">Small</button>'+
        '<button class="chip-btn" id="touch-chip" type="button">Chip</button>'+
        '<label><input id="touch-checkbox" type="checkbox"> Checkbox</label>'+
        '<details><summary id="touch-summary">Summary</summary><p>Details fixture</p></details>'+
        '<a href="#touch-message" id="touch-link">Fixture link</a>'+
        '<div class="hit" id="touch-hit" tabindex="0">Search result fixture</div>'+
        '<ul class="compose-popup" style="position:static"><li id="touch-suggestion">Suggestion fixture</li></ul>'+
        '<div class="modal"><ul class="picker-list"><li id="touch-picker">Picker fixture</li></ul></div>'+
        '<table class="table"><tbody><tr id="touch-table-row"><td>Clickable row fixture</td></tr></tbody></table>';
      document.querySelector('#transcript').replaceChildren(message,d.codeBlock(codeText,'js'),samples);
    }""", mobile)


server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), functools.partial(QuietHandler, directory=str(ROOT / "web")))
threading.Thread(target=server.serve_forever, daemon=True).start()
try:
    with sync_playwright() as pw:
        browser = pw.chromium.launch(executable_path=chromium_executable(pw), headless=True, args=["--no-sandbox"])

        mobile_context = browser.new_context(viewport={"width": 390, "height": 844}, is_mobile=True, has_touch=True)
        mobile = mobile_context.new_page()
        errors = []
        mobile.on("pageerror", lambda error: errors.append(str(error)))
        install_fixture(mobile, True)
        check(mobile.evaluate('matchMedia("(pointer: coarse)").matches && matchMedia("(hover: none)").matches'), "mobile fixture uses coarse pointer and no hover")
        check_empty_composer_hit_area(mobile, "portrait")

        def touch(cdp, kind, x, y):
            points = [{"x": x, "y": y}] if kind not in ("touchEnd", "touchCancel") else []
            cdp.send("Input.dispatchTouchEvent", {"type": kind, "touchPoints": points})

        def swipe(cdp, start, end, steps=5):
            touch(cdp, "touchStart", *start)
            for step in range(1, steps + 1):
                x = round(start[0] + (end[0] - start[0]) * step / steps)
                y = round(start[1] + (end[1] - start[1]) * step / steps)
                touch(cdp, "touchMove", x, y)
            touch(cdp, "touchEnd", *end)

        def wait_for_scroll_settled(locator):
            locator.evaluate("""element=>new Promise(resolve=>{
              let previousLeft=element.scrollLeft;
              let previousTop=element.scrollTop;
              let stableSince=performance.now();
              const sample=now=>{
                const left=element.scrollLeft,top=element.scrollTop;
                if(Math.abs(left-previousLeft)>0.5||Math.abs(top-previousTop)>0.5){
                  previousLeft=left;previousTop=top;stableSince=now;
                }
                if(now-stableSince>=200){resolve();return;}
                requestAnimationFrame(sample);
              };
              requestAnimationFrame(sample);
            })""")

        cdp = mobile_context.new_cdp_session(mobile)
        check(mobile.evaluate("""()=>{
          const target=document.elementFromPoint(2,400);
          return target?.closest('#transcript')===document.querySelector('#transcript') && !target.closest('.msg, button, a[href], input, textarea, select');
        }"""), "edge-open fixture starts on the blank transcript gutter")
        touch(cdp, "touchStart", 2, 400)
        for point in ((8, 400), (18, 401), (44, 402), (112, 405)):
            touch(cdp, "touchMove", *point)
        touch(cdp, "touchCancel", 112, 405)
        check(mobile.locator("#menu-btn").get_attribute("aria-expanded") == "false", "cancelled edge gestures do not open the drawer")
        swipe(cdp, (2, 400), (112, 405), steps=22)
        mobile.wait_for_function('document.querySelector("#menu-btn").getAttribute("aria-expanded")==="true"')
        check(mobile.locator("#sidebar-scrim").is_visible(), "rightward edge swipe opens the drawer on touchend")
        mobile.wait_for_function("""()=>{
          const sidebar=document.querySelector('#sidebar');
          const box=sidebar.getBoundingClientRect();
          return getComputedStyle(sidebar).visibility==='visible'
            && getComputedStyle(sidebar).transform==='none'
            && box.left<=180&&box.right>180&&box.top<=400&&box.bottom>400
            && !sidebar.getAnimations().some(animation=>animation.playState==='running');
        }""")
        session_row = mobile.locator("#sessions .session-open").first
        row_box = session_row.bounding_box()
        check(row_box is not None, "open drawer fixture contains populated session rows")
        row_start = (row_box["x"] + row_box["width"] / 2, row_box["y"] + row_box["height"] / 2)
        mobile.evaluate("""()=>{
          window.__touchSessionRowClickCount=0;
          window.__touchSessionRowClickTracker=e=>{
            const target=e.target instanceof Element?e.target:null;
            if(target?.closest('#sessions .session-open'))window.__touchSessionRowClickCount++;
          };
          document.addEventListener('click',window.__touchSessionRowClickTracker);
        }""")
        swipe(cdp, row_start, (row_start[0] - 110, row_start[1] + 5), steps=22)
        mobile.wait_for_function('document.querySelector("#menu-btn").getAttribute("aria-expanded")==="false"')
        check(mobile.locator("#sidebar-scrim").is_hidden(), "leftward drawer swipe closes it")
        check(mobile.evaluate("window.__touchSessionRowClickCount===0"), "closing swipe on a session row does not activate the row")

        mobile.locator("#menu-btn").tap()
        check(mobile.locator("#sidebar").is_visible(), "menu button still opens the drawer by touch")
        mobile.wait_for_function("""()=>{
          const sidebar=document.querySelector('#sidebar');
          return getComputedStyle(sidebar).visibility==='visible'
            && getComputedStyle(sidebar).transform==='none'
            && !sidebar.getAnimations().some(animation=>animation.playState==='running');
        }""")
        session_list = mobile.locator("#sessions")
        session_list.evaluate("e=>e.scrollTop=0")
        scroll_row = mobile.locator("#sessions .session-open").first
        scroll_box = scroll_row.bounding_box()
        scroll_start = (scroll_box["x"] + scroll_box["width"] / 2, scroll_box["y"] + scroll_box["height"] / 2)
        touch(cdp, "touchStart", *scroll_start)
        touch(cdp, "touchMove", scroll_start[0] + 8, scroll_start[1])
        touch(cdp, "touchMove", scroll_start[0] + 8, scroll_start[1] - 40)
        touch(cdp, "touchMove", scroll_start[0] + 8, scroll_start[1] - 120)
        touch(cdp, "touchEnd", scroll_start[0] + 8, scroll_start[1] - 120)
        mobile.wait_for_function('document.querySelector("#sessions").scrollTop > 0')
        wait_for_scroll_settled(session_list)
        check(session_list.evaluate("e=>e.scrollTop>0"), "session list remains scrolled after momentum settles")
        check(mobile.locator("#menu-btn").get_attribute("aria-expanded") == "true", "right drift followed by vertical movement keeps the drawer open")
        check(mobile.evaluate("window.__touchSessionRowClickCount===0"), "right drift followed by vertical list scrolling does not activate the session")
        mobile.evaluate("""()=>{
          document.removeEventListener('click',window.__touchSessionRowClickTracker);
          delete window.__touchSessionRowClickTracker;delete window.__touchSessionRowClickCount;
        }""")
        check(mobile.evaluate("document.elementFromPoint(380,400)===document.querySelector('#sidebar-scrim')"), "settled scrim tap point hits the scrim")
        mobile.evaluate("""()=>{
          const scrim=document.querySelector('#sidebar-scrim');
          window.__touchScrimClickCount=0;
          window.__touchScrimClickTracker=e=>{if(e.target===scrim)window.__touchScrimClickCount++;};
          scrim.addEventListener('click',window.__touchScrimClickTracker);
        }""")
        touch(cdp, "touchStart", 380, 400)
        touch(cdp, "touchEnd", 380, 400)
        mobile.wait_for_function('document.querySelector("#menu-btn").getAttribute("aria-expanded")==="false"')
        check(mobile.evaluate("window.__touchScrimClickCount===1"), "touching the scrim generates one scrim click")
        check(mobile.locator("#sidebar-scrim").is_hidden(), "tapping the scrim closes the drawer")
        check(mobile.evaluate('document.activeElement.id') == "menu-btn", "scrim dismissal returns focus to the drawer trigger")
        mobile.evaluate("""()=>{
          const scrim=document.querySelector('#sidebar-scrim');
          scrim.removeEventListener('click',window.__touchScrimClickTracker);
          delete window.__touchScrimClickTracker;delete window.__touchScrimClickCount;
        }""")

        mobile.locator("#menu-btn").focus()
        mobile.keyboard.press("Enter")
        check(mobile.locator("#menu-btn").get_attribute("aria-expanded") == "true", "keyboard still opens the drawer")
        check(mobile.evaluate('document.activeElement.id') == "new-session", "keyboard drawer open retains the existing focus destination")
        mobile.keyboard.press("Escape")
        check(mobile.locator("#menu-btn").get_attribute("aria-expanded") == "false", "Escape still closes the drawer")
        check(mobile.evaluate('document.activeElement.id') == "menu-btn", "Escape returns focus to the drawer trigger")

        selectors = {
            "menu icon": "#menu-btn", "activity icon": "#notes-btn", "status model": "#status-model", "small button": "#touch-small",
            "tab": '#tabs button[data-view="chat"]', "chip": "#touch-chip", "theme select": "#theme",
            "checkbox": "#touch-checkbox", "summary": "#touch-summary", "link": "#touch-link",
            "search result": "#touch-hit", "composer suggestion": "#touch-suggestion",
            "picker item": "#touch-picker", "table row": "#touch-table-row",
            "message menu": "#touch-message > .msg-menu", "code copy": ".copy",
        }
        for label, selector in selectors.items():
            rect = mobile.locator(selector).evaluate("e=>{const r=e.getBoundingClientRect();return [r.width,r.height]}")
            check(rect[0] >= 44 and rect[1] >= 44, f"{label} touch target is at least 44x44px ({rect[0]:.1f}x{rect[1]:.1f})")
        undersized = mobile.evaluate("""()=>[...document.querySelectorAll('button:not(.sr-only),a[href]:not(.sr-only),input:not([type=hidden]):not(.sr-only),select:not(.sr-only),summary:not(.sr-only),[role=button]:not(.sr-only),[role^=menuitem]:not(.sr-only),.hit,.compose-popup li,.modal .picker-list li,.table tbody tr')]
          .filter(e=>{const r=e.getBoundingClientRect(),s=getComputedStyle(e);return r.width&&r.height&&s.display!=='none'&&s.visibility!=='hidden'&&(r.width<44||r.height<44)})
          .map(e=>e.tagName.toLowerCase()+(e.id?'#'+e.id:''))""")
        check(not undersized, "all visible native and custom touch targets meet 44px: " + repr(undersized))
        copy = mobile.locator(".copy")
        check(copy.evaluate("e=>getComputedStyle(e).opacity") == "1", "code copy is visible without hover")
        copy.tap()
        check(mobile.evaluate("__touchCopies[0] === __touchCode"), "visible code copy action is tappable")

        code = mobile.locator(".codeblock pre")
        check(code.evaluate("e=>e.scrollWidth>e.clientWidth"), "long code fixture has its own horizontal scroll range")
        code_box = code.bounding_box()
        swipe(cdp, (code_box["x"] + code_box["width"] - 12, code_box["y"] + code_box["height"] / 2),
              (code_box["x"] + 24, code_box["y"] + code_box["height"] / 2))
        mobile.wait_for_function('document.querySelector(".codeblock pre").scrollLeft > 0')
        wait_for_scroll_settled(code)
        check(mobile.locator("#menu-btn").get_attribute("aria-expanded") == "false", "horizontal code scrolling does not open the drawer")

        mobile.locator("#touch-message > .msg-menu").tap()
        menu = mobile.get_by_role("menu", name="Message actions")
        labels = mobile.locator(".popover button").all_text_contents()
        check(menu.is_visible(), "message actions remain available by tapping ⋯")
        popover_rect = mobile.locator(".popover button").first.evaluate("e=>{const r=e.getBoundingClientRect();return [r.width,r.height]}")
        check(popover_rect[0] >= 44 and popover_rect[1] >= 44, "popover items are at least 44x44px")
        mobile.keyboard.press("Escape")

        transcript = mobile.locator("#transcript")
        transcript.evaluate("e=>e.scrollTop=0")
        scroll_box = mobile.locator("#scroll-fixture").bounding_box()
        sx, sy = 20, max(scroll_box["y"] + 20, 120)
        touch(cdp, "touchStart", sx, sy)
        touch(cdp, "touchMove", sx, sy - 100)
        touch(cdp, "touchEnd", sx, sy - 100)
        mobile.wait_for_timeout(100)
        check(transcript.evaluate("e=>e.scrollTop > 0"), "vertical touch movement still scrolls the transcript")
        check(mobile.locator(".popover").count() == 0, "vertical scrolling does not trigger the long-press menu")

        wait_for_scroll_settled(transcript)
        transcript.evaluate("e=>e.scrollTo({top:0,behavior:'instant'})")
        wait_for_scroll_settled(transcript)
        check(transcript.evaluate("e=>e.scrollTop===0"), "settled transcript is really at top")
        text_bounds = mobile.evaluate("""()=>{
          const bubble=document.querySelector('#touch-message .bubble');
          const text=bubble.firstChild;
          const range=document.createRange();range.selectNodeContents(text);
          const r=range.getBoundingClientRect(),x=r.x+Math.min(4,r.width/2),y=r.y+r.height/2;
          const hit=document.elementFromPoint(x,y);
          const caret=document.caretPositionFromPoint?.(x,y);
          const caretRange=document.caretRangeFromPoint?.(x,y);
          return {x,y,width:r.width,height:r.height,
            isText:(caret?.offsetNode??caretRange?.startContainer)===text,
            isMessageBubble:hit?.closest('#touch-message .bubble')===bubble,
            isFiller:!!hit?.closest('#scroll-fixture')};
        }""")
        tx, ty = text_bounds["x"], text_bounds["y"]
        check(text_bounds["isText"] and text_bounds["isMessageBubble"] and not text_bounds["isFiller"], "settled interior touch point hits the intended message text, not the filler")
        mobile.evaluate("""()=>{
          const text=document.querySelector('#touch-message .bubble').firstChild;
          const selection=getSelection(),range=document.createRange();
          range.selectNodeContents(text);selection.removeAllRanges();selection.addRange(range);
          window.__touchSelectionBefore={text:selection.toString(),anchorNode:selection.anchorNode,
            anchorOffset:selection.anchorOffset,focusNode:selection.focusNode,focusOffset:selection.focusOffset};
          window.__touchBubbleMovePrevented=null;
          window.__touchBubbleMoveTracker=e=>{
            const target=e.target instanceof Element?e.target:null;
            if(target?.closest('#touch-message .bubble'))window.__touchBubbleMovePrevented=e.defaultPrevented;
          };
          document.addEventListener('touchmove',window.__touchBubbleMoveTracker,true);
        }""")
        touch(cdp, "touchStart", tx, ty)
        mobile.wait_for_timeout(550)
        touch(cdp, "touchMove", tx + min(text_bounds["width"] - 8, 160), ty)
        touch(cdp, "touchEnd", tx + min(text_bounds["width"] - 8, 160), ty)
        check(mobile.locator(".popover").count() == 0, "long touch and drag on bubble text do not open message actions")
        check(mobile.evaluate("window.__touchBubbleMovePrevented===false"), "interior bubble text movement is not cancelled")
        check(mobile.evaluate("""()=>{
          const selection=getSelection(),before=window.__touchSelectionBefore;
          return selection.toString()===before.text&&selection.anchorNode===before.anchorNode
            &&selection.anchorOffset===before.anchorOffset&&selection.focusNode===before.focusNode
            &&selection.focusOffset===before.focusOffset;
        }"""), "touch hold-and-drag preserves an explicitly created interior text selection")
        mobile.evaluate("""()=>{
          document.removeEventListener('touchmove',window.__touchBubbleMoveTracker,true);
          delete window.__touchBubbleMoveTracker;delete window.__touchBubbleMovePrevented;
          delete window.__touchSelectionBefore;
        }""")

        mobile.evaluate("getSelection().removeAllRanges()")
        wait_for_scroll_settled(transcript)
        check(transcript.evaluate("e=>e.scrollTop===0"), "settled transcript keeps bubble text visible for the edge gesture")
        edge_text = mobile.evaluate("""()=>{
          const bubble=document.querySelector('#touch-message .bubble');
          const text=bubble.firstChild;
          const range=document.createRange();range.selectNodeContents(text);
          const r=range.getBoundingClientRect(),x=24,y=r.y+r.height/2;
          const hit=document.elementFromPoint(x,y);
          const caret=document.caretPositionFromPoint?.(x,y);
          const caretRange=document.caretRangeFromPoint?.(x,y);
          window.__touchEdgeMovePrevented=null;
          window.__touchEdgeMoveTracker=e=>{
            const target=e.target instanceof Element?e.target:null;
            if(target?.closest('#touch-message .bubble'))window.__touchEdgeMovePrevented=e.defaultPrevented;
          };
          document.addEventListener('touchmove',window.__touchEdgeMoveTracker,true);
          return {left:r.left,right:r.right,y,width:r.width,height:r.height,
            isText:(caret?.offsetNode??caretRange?.startContainer)===text,
            isBubble:hit?.closest('#touch-message .bubble')===bubble,
            isFiller:!!hit?.closest('#scroll-fixture'),visible:y>=0&&y<innerHeight};
        }""")
        check(edge_text["left"] <= 24 < edge_text["right"] and edge_text["isText"] and edge_text["isBubble"] and not edge_text["isFiller"] and edge_text["visible"], "exact edge touch point hits visible message text, not the attachment")
        mobile.evaluate("""()=>{
          const text=document.querySelector('#touch-message .bubble').firstChild;
          const selection=getSelection(),range=document.createRange();
          range.selectNodeContents(text);selection.removeAllRanges();selection.addRange(range);
          window.__touchEdgeSelectionBefore={text:selection.toString(),anchorNode:selection.anchorNode,
            anchorOffset:selection.anchorOffset,focusNode:selection.focusNode,focusOffset:selection.focusOffset};
        }""")
        touch(cdp, "touchStart", 24, edge_text["y"])
        mobile.wait_for_timeout(550)
        touch(cdp, "touchMove", 144, edge_text["y"])
        touch(cdp, "touchEnd", 144, edge_text["y"])
        check(mobile.evaluate("window.__touchEdgeMovePrevented === false"), "edge text long-hold and drag are not cancelled by drawer handling")
        check(mobile.locator("#menu-btn").get_attribute("aria-expanded") == "false", "dragging selectable text at the drawer edge does not open it")
        check(mobile.evaluate("""()=>{
          const selection=getSelection(),before=window.__touchEdgeSelectionBefore;
          return selection.toString()===before.text&&selection.anchorNode===before.anchorNode
            &&selection.anchorOffset===before.anchorOffset&&selection.focusNode===before.focusNode
            &&selection.focusOffset===before.focusOffset;
        }"""), "touch hold-and-drag preserves an explicitly created edge text selection")
        mobile.evaluate("""()=>{
          document.removeEventListener('touchmove',window.__touchEdgeMoveTracker,true);
          delete window.__touchEdgeMoveTracker;delete window.__touchEdgeMovePrevented;
          delete window.__touchEdgeSelectionBefore;
        }""")

        transcript.evaluate("e=>e.scrollTop=0")
        mobile.evaluate("getSelection().removeAllRanges()")
        message_box = mobile.locator("#touch-message").bounding_box()
        lx, ly = message_box["x"] + 24, message_box["y"] + 16
        touch(cdp, "touchStart", lx, ly)
        mobile.wait_for_timeout(550)
        touch(cdp, "touchEnd", lx, ly)
        mobile.wait_for_function('document.querySelector(".popover") !== null', timeout=1500)
        check(mobile.get_by_role("menu", name="Message actions").is_visible(), "stationary long-press opens message actions")
        long_press_labels = mobile.locator(".popover button").all_text_contents()
        check(long_press_labels == labels, "long-press opens the same action menu as ⋯")
        mobile.keyboard.press("Escape")
        check(not errors, "mobile gestures and controls produce no page errors: " + repr(errors))
        mobile_context.close()

        with browser.new_context(viewport={"width": 844, "height": 390}, is_mobile=True, has_touch=True) as landscape_context:
            landscape = landscape_context.new_page()
            install_fixture(landscape, True)
            check_empty_composer_hit_area(landscape, "landscape")

        desktop_context = browser.new_context(viewport={"width": 1280, "height": 900}, has_touch=False)
        desktop = desktop_context.new_page()
        desktop_errors = []
        desktop.on("pageerror", lambda error: desktop_errors.append(str(error)))
        install_fixture(desktop, False)
        check(not desktop.evaluate('matchMedia("(pointer: coarse)").matches'), "desktop fixture retains a fine primary pointer")
        icon = desktop.locator("#notes-btn").evaluate("e=>{const r=e.getBoundingClientRect();return [r.width,r.height]}")
        small = desktop.locator("#touch-small").evaluate("e=>{const r=e.getBoundingClientRect();return [r.width,r.height]}")
        check(icon == [34, 34] and small[1] < 44, "fine-pointer icon and small-button density is unchanged")
        check(desktop.locator(".copy").evaluate("e=>getComputedStyle(e).opacity") == "0", "code copy remains hover-revealed on desktop")
        desktop.locator(".codeblock").hover()
        check(desktop.locator(".copy").evaluate("e=>getComputedStyle(e).opacity") == "1", "desktop hover still reveals code copy")
        desktop.locator(".copy").click()
        check(desktop.evaluate("__touchCopies[0]") == "const fixture = 'copied';", "mouse still activates code copy")

        text = desktop.locator("#touch-message .bubble")
        box = text.bounding_box()
        desktop.mouse.move(box["x"] + 3, box["y"] + box["height"] / 2)
        desktop.mouse.down()
        desktop.mouse.move(box["x"] + 220, box["y"] + box["height"] / 2)
        desktop.mouse.up()
        check("Touch fixture message" in desktop.evaluate("getSelection().toString()"), "mouse text selection remains available")
        check(desktop.locator(".popover").count() == 0, "mouse text selection does not open message actions")
        trigger = desktop.locator("#touch-message > .msg-menu")
        trigger.focus()
        desktop.keyboard.press("Enter")
        check(desktop.get_by_role("menu", name="Message actions").is_visible(), "keyboard still opens message actions")
        desktop.keyboard.press("Escape")
        check(desktop.evaluate("document.activeElement.id") == "touch-message-menu", "message menu closes on Escape and restores trigger focus")
        trigger.click()
        check(desktop.get_by_role("menu", name="Message actions").is_visible(), "mouse still opens message actions")
        desktop.keyboard.press("Escape")
        check(not desktop_errors, "desktop controls produce no page errors: " + repr(desktop_errors))

        desktop.evaluate("""()=>{
          document.documentElement.style.setProperty('--read-scale','2');
          const probe=document.createElement('button');
          probe.id='scrim-underlay-probe';probe.type='button';probe.textContent='Underlay';
          Object.assign(probe.style,{position:'absolute',zIndex:'1',right:'1rem',top:'1rem',width:'4rem',height:'3rem'});
          probe.addEventListener('click',()=>probe.dataset.clicked='true');
          document.querySelector('.body').append(probe);
          __touch814.openSidebar();
        }""")
        check(desktop.evaluate("""!matchMedia('(max-width: 51.25rem)').matches && parseFloat(getComputedStyle(document.documentElement).fontSize) >= 30 && getComputedStyle(document.querySelector('#sidebar')).position === 'absolute'"""),
              "200% reading size selects the container-query drawer outside the viewport breakpoint")
        check(desktop.locator("#sidebar-scrim").is_visible(), "enlarged-text drawer displays its scrim")
        probe = desktop.locator("#scrim-underlay-probe").bounding_box()
        desktop.mouse.click(probe["x"] + probe["width"] / 2, probe["y"] + probe["height"] / 2)
        check(desktop.evaluate("""document.querySelector('#menu-btn').getAttribute('aria-expanded') === 'false' && !document.querySelector('#scrim-underlay-probe').dataset.clicked"""),
              "enlarged-text scrim closes drawer without clicks reaching content behind it")
        check(not desktop_errors, "enlarged-text drawer produces no page errors: " + repr(desktop_errors))
        desktop_context.close()
        browser.close()
finally:
    server.shutdown()
