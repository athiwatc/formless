"""Local shipped-UI fixture support; no daemon, credentials or remote sources."""
import functools
import http.server
from pathlib import Path
import threading
from playwright.sync_api import sync_playwright

from browser_fixture import chromium_executable

class Quiet(http.server.SimpleHTTPRequestHandler):
    def log_message(self, *_):
        pass

def run(root, hook, check, app=None):
    server = http.server.ThreadingHTTPServer(('127.0.0.1',0), functools.partial(Quiet,directory=str(root/'web')))
    thread=threading.Thread(target=server.serve_forever,daemon=True);thread.start()
    try:
        with sync_playwright() as p:
            browser=p.chromium.launch(executable_path=chromium_executable(p),headless=True,args=['--no-sandbox'])
            page=browser.new_page(viewport={'width':1000,'height':900})
            def expose(route):
                source=(app or root/'web/app.js').read_text();end=source.rfind('\n})();');assert end>0
                route.fulfill(status=200,content_type='text/javascript',body=source[:end]+hook+source[end:])
            page.route('**/app.js*',expose)
            page.goto(f'http://127.0.0.1:{server.server_port}/')
            page.wait_for_function('!!window.__fixture')
            check(page)
            browser.close()
    finally:
        server.shutdown();server.server_close();thread.join(timeout=5)

import argparse
parser=argparse.ArgumentParser()
parser.add_argument('--app',type=Path,help='Optional baseline JS for negative control')
args=parser.parse_args()
hook=r'''
  const fixturePending=[];
  const fixtureDecisions=[];
  act=async req=>{
    if(req.type==='get_tool')return new Promise(resolve=>fixturePending.push({id:req.id,resolve}));
    fixtureDecisions.push(req);return {started:true,attempt_id:'narrowing-fixture'};
  };
  const fixtureTool=id=>({id,name:'Fixture '+id,description:'inert fixture',current_version:1,invocations:0,
    capabilities:['fs:read:$input.root'],memory_mb:16,tags:[],updated_at:'2026-11-01T00:00:00Z'});
  window.__fixture={
    setup(){ $('pair').classList.add('hidden');$('app').classList.remove('hidden');
      S.tools=['A','B'].map(fixtureTool);S.daemonOnline=true;S.modules=[];S.modelStats=[]; },
    start(view,id){S.view=view;if(view==='metrics')S.metricTool=id;renderChrome();void selectTool(id,true);},
    reply(index,ok){const p=fixturePending.splice(index,1)[0];p.resolve(ok?{tool:fixtureTool(p.id),versions:[],metrics:{},uses:[],capability_audit:{window_days:30,window_start:'2026-10-02T00:00:00Z',window_end:'2026-11-01T00:00:00Z',invocations:2,evidence_eligible_invocations:1,evidence_complete_invocations:1,evidence_incomplete_invocations:0,evidence_excluded_invocations:0,evidence_unrecorded_invocations:1,network_scope_caution:'Observed hosts are evidence, not a safe narrowing target. This exercised broad/wildcard network grant is retained because replacing it with an exact host can add private/local-address access.',capabilities:[{declared:'fs:read:$input.root',declared_versions:[1],exercised:['fs:read:/workspace'],eligible_invocations:1,exercised_invocations:1,unused_invocations:0,unknown_invocations:1},{declared:'net',declared_versions:[1],exercised:['net:api.example.com'],eligible_invocations:1,exercised_invocations:1,unused_invocations:0,unknown_invocations:0}],suggested_narrowing:['fs:read:$input.root']}}:null);},
    pending(){return fixturePending.map(p=>p.id);},
    decisions(){return fixtureDecisions;},
    selected(){return S.selectedTool;}
  };
'''
def check(page):
    page.set_default_timeout(5000)
    page.evaluate('__fixture.setup();__fixture.start("tools","A")')
    assert 'Loading Tool details' in page.locator('#tool-detail').inner_text()
    page.evaluate('__fixture.reply(0,false)')
    page.wait_for_function('document.querySelector("#tool-detail").textContent.includes("Could not load Tool details")')
    page.locator('#tool-detail').get_by_role('button',name='Retry',exact=True).click()
    assert page.evaluate('__fixture.pending()')==['A']
    assert 'Could not load' not in page.locator('#tool-detail').inner_text()
    page.evaluate('__fixture.reply(0,true)')
    page.wait_for_function('document.querySelector("#tool-detail h3")?.textContent.includes("Fixture A")')
    assert 'fs:read:/workspace' in page.locator('#tool-detail').inner_text()
    assert 'Observed hosts are evidence, not a safe narrowing target.' in page.locator('#tool-detail').inner_text()
    assert '1 eligible' in page.locator('#tool-detail').inner_text()
    assert 'unrecorded' in page.locator('#tool-detail').inner_text()
    detail=page.locator('#tool-detail')
    detail.get_by_role('button',name='Accept & replay').click()
    page.wait_for_function('__fixture.decisions().length===1')
    detail.get_by_role('button',name='Reject',exact=True).click()
    page.wait_for_function('__fixture.decisions().length===2')
    detail.get_by_role('button',name='Ignore',exact=True).click()
    page.wait_for_function('__fixture.decisions().length===3')
    assert page.evaluate('__fixture.decisions().map(d=>d.action)')==['accept','reject','ignore']
    assert page.evaluate('__fixture.decisions()[0].proposal')==['fs:read:$input.root']
    page.evaluate('__fixture.start("tools","A");__fixture.reply(0,false)')
    assert 'Fixture A' in page.locator('#tool-detail').inner_text(), 'cached detail retained after failed refresh'
    assert page.locator('#tool-detail').get_by_role('button',name='Retry',exact=True).count()==0
    page.evaluate('__fixture.start("metrics","B");__fixture.reply(0,false)')
    page.wait_for_function('document.querySelector("#metric-detail").textContent.includes("Could not load Tool details")')
    page.locator('#metric-detail').get_by_role('button',name='Retry',exact=True).click()
    assert page.evaluate('__fixture.pending()')==['B']
    page.evaluate('__fixture.reply(0,true)')
    page.wait_for_function('document.querySelector("#metric-detail h3")?.textContent.includes("Fixture B")')
    page.evaluate('__fixture.start("tools","A");__fixture.start("tools","B");__fixture.reply(0,false)')
    assert page.evaluate('__fixture.selected()')=='B'
    assert 'Could not load' not in page.locator('#tool-detail').inner_text(), 'late failure cannot replace newer selection'
    page.evaluate('__fixture.reply(0,true)')
    page.wait_for_function('document.querySelector("#tool-detail h3")?.textContent.includes("Fixture B")')
    page.evaluate('__fixture.start("tools","A");__fixture.reply(0,false)')
    page.wait_for_function('document.querySelector("#tool-detail").textContent.includes("Could not load Tool details")')
    page.evaluate('__fixture.start("tools","B")')
    assert 'Could not load' not in page.locator('#tool-detail').inner_text(), 'selection change clears prior failure'
    page.evaluate('__fixture.reply(0,true)')
    page.evaluate('__fixture.start("tools","A");__fixture.start("tools","A");__fixture.reply(1,true)')
    page.wait_for_function('document.querySelector("#tool-detail h3")?.textContent.includes("Fixture A")')
    page.evaluate('__fixture.reply(0,false)')
    assert 'Could not load' not in page.locator('#tool-detail').inner_text(), 'late same-id failure cannot replace newer success'
    print('PASS Tools/Metrics retry and refresh behavior; capability narrowing accept/reject/ignore requests retain the proposed dynamic template')
run(Path(__file__).resolve().parent,hook,check,args.app)
