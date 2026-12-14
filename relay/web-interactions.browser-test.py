#!/usr/bin/env python3
"""Chromium interaction regressions using a local app and synthetic replies.

Run with Python Playwright and /usr/bin/chromium. No live grants, devices,
provider credentials, or push services are used.
"""
import argparse
import functools
import http.server
from pathlib import Path
import re
import threading

from playwright.sync_api import expect, sync_playwright

from browser_fixture import chromium_executable

ROOT = Path(__file__).resolve().parent
HOOK = r"""
  const F = window.__interaction = { calls: [], replies: {}, refreshes: 0 };
  const timestamp = "2026-11-02T12:00:00Z";
  const session = (id, name, extra) => ({id, name, updated_at:timestamp, ...extra});
  const grant = (id) => ({tool_id:id,tool_name:"Tool "+id,capability:"fs:"+id,scope:"always",granted_at:timestamp});
  F.grants = [grant("A"), grant("B")];
  F.reply = (kind, ...values) => F.replies[kind] = values;
  request = async (req) => {
    // Retain only a synthetic projection of account fields for assertions.
    const {api_key, ...record} = req;
    F.calls.push(record.type === "upsert_provider" ? {...record, hasKey:!!api_key} : structuredClone(record));
    const queue = F.replies[req.type];
    if (queue?.length) {
      const reply = queue.shift();
      if (reply.pending) return new Promise((resolve, reject) => {
        F.finish = (value) => value.error ? reject(Object.assign(new Error(value.error), {daemonResponse:!!value.daemon})) : resolve(value);
      });
      if (reply.error) throw Object.assign(new Error(reply.error), {daemonResponse:!!reply.daemon});
      return reply;
    }
    if (req.type === "get_session_page" || req.type === "get_session") return {
      session:S.sessions.find(s=>s.id===req.id), messages:[], queued_items:[], history_has_older:false, history_revision:0,
    };
    if (req.type === "session_usage") return {runs:0,total:{steps:0,prompt_tokens:0,completion_tokens:0}};
    if (req.type === "list_approvals") return F.grants;
    if (req.type === "revoke_grant") {
      F.grants = F.grants.filter(g=>g.tool_id!==req.tool_id);
      return {revoked:true, still_trusted:[]};
    }
    if (req.type === "undo_registry_change_if_current") {
      if (req.change_id !== F.latest) throw new Error("Undo is no longer available for that Tool change");
      F.latest = null;
      return {undone:"fixture change"};
    }
    return {};
  };
  refreshDescriptionReviews = async () => {};
  refreshSettings = async () => {F.refreshes++;};
  reviewSkill = async () => {};
  F.reveal = (view="chat") => {
    $("pair").classList.add("hidden"); $("app").classList.remove("hidden");
    S.view=view; S.channel={}; S.daemonOnline=true;
    renderChrome();
  };
  F.keyboard = () => {
    F.reveal();
    S.current="first";
    S.sessions=[session("first","First Session",{pinned:true}),session("second","Second Session",{last_run_status:"paused"})];
    S.running.add("first");
    renderSessions(); renderComposer();
    S.unread=105; renderStatus();
  };
  F.edit = () => beginEdit({id:"message",content:"Editing fixture"});
  F.registry = (id, name) => {
    if (id) F.latest=id;
    onEvent({type:"registry_changed",change:{change_id:id,author:"user",action:"retired",name,to_version:1}});
  };
  F.devices = () => {
    F.reveal("settings");
    S.relayClients=[{cid:"fixture",user_agent:"Synthetic browser",first_seen:timestamp,last_seen:timestamp}];
    $("settings").replaceChildren(relayDevicesSection());
  };
  F.approvals = () => {
    F.reveal("approvals");
    S.grants=[...F.grants]; S.grantsSelected=new Set(); renderApprovals();
  };
  F.dialogActions = () => {
    F.reveal();
    S.current="first";
    S.sessions=[session("first","First Session"),session("second","Second Session")];
    S.liveRun={id:"run-a",ended:true,answerId:"answer-a"};
    S.queued=[{id:7,revision:12,content:"  first\r\nsecond  "}];
    renderQueue();
    F.reply("list_models", {models:["first-model","other-model"]});
    F.reply("run_files", {run_id:"run-a",files:[{path:"fixture.txt",status:"modified",revertible:true}]});
    const controls=h("div", {id:"fixture-actions"}, rateButtons("answer-a"),
      h("button", {type:"button",onclick:showRunFiles}, "Files"));
    $("composer").prepend(controls);
  };
  F.reviseQueued = () => onEvent({type:"queue_changed", session_id:S.current, queued:[{...S.queued[0], revision:13}]});
  F.legacyQueued = () => { delete S.queued[0].revision; renderQueue(); };
  F.askFixtureQuestion = () => onEvent({type:"user_question",session_id:"first",question_id:"question-a",question:"Fixture question"});
  F.advanceRun = () => onEvent({type:"run_started",session_id:S.current,run_id:"run-b"});
  F.switchFixtureSession = () => { S.current="second"; sessionSeq++; };
  F.draft = (kind) => {
    F.reveal("settings");
    return ({job:newJob, mcp:addMcpServer, skill:addSkill, role:()=>editRole("",{},["default"]),
      provider:()=>editProvider(null), memory:()=>editMemory(null)})[kind]();
  };
  F.push = (mode) => {
    F.reveal("settings");
    S.room="fixture-room"; S.local=false; S.relayReady=mode !== "offline";
    let subscription={endpoint:"https://push-fixture.invalid/only",toJSON(){return {endpoint:this.endpoint};},async unsubscribe(){
      F.localStarted = true;
      await window.recordInteraction("local");
      if (mode==="local-failure") throw new Error("synthetic failure");
      subscription=null;
      return true;
    }};
    Object.defineProperty(navigator,"serviceWorker",{value:{getRegistration:async()=>({
      active:{postMessage:async(message,ports=[])=>{
        await window.recordInteraction(message.type);
        const record=message.type==="formless-push-rotation-request"?{state:"none"}
          :message.type==="formless-push-rotation-cancel"?{state:"disabled",relayEndpoint:null,sourceEndpoint:null,currentEndpoint:subscription?subscription.endpoint:null,revision:"fixture-disabled"}
          :message.type==="formless-push-rotation-cancel-complete"?{state:"disabled",relayEndpoint:null,sourceEndpoint:null,currentEndpoint:null,revision:"fixture-cleared"}
          :null;
        if(record) ports[0]?.postMessage(record);
      }},
      pushManager:{getSubscription:async()=>subscription}
    })}});
    class FixtureSocket extends EventTarget {
      readyState = mode==="offline" ? 3 : 1;
      send(text) {
        const {relay,id} = JSON.parse(text);
        void window.recordInteraction(relay);
        if (relay === "push_subscribe") { F.pushSent = true; return; }
        S.pushRemovalAck?.(this,"unrelated-id");
        if (mode==="timeout") return;
        setTimeout(async ()=> {
          await window.recordInteraction("relay-ack");
          S.pushRemovalAck?.(this,id);
        },70);
      }
      close() {
        if (this.readyState !== 3) {
          this.readyState=3;
          void window.recordInteraction("closed");
        }
        this.dispatchEvent(new Event("close"));
      }
    }
    S.ws=new FixtureSocket();
    F.finishRegistration = async () => {
      await window.recordInteraction("relay-registered");
      S.pushRegistration?.finish(S.ws);
    };
    F.closePushSocket = () => S.ws.close();
    if (mode.startsWith("registration-")) void restorePushSubscription(S.ws);
    sessionStorage.setItem("formless_secret","synthetic-pairing-marker");
    S.settings={};
    renderSettings();
  };
"""


class Quiet(http.server.SimpleHTTPRequestHandler):
    def log_message(self, *_):
        pass


def calls(page, kind):
    return page.evaluate('type => __interaction.calls.filter(call => call.type === type)', kind)


def keyboard(page):
    page.evaluate('__interaction.keyboard()')
    toggle = page.get_by_role("button", name=re.compile(r"^Activity log, \d+ unread$"))
    close = page.get_by_role("button", name="Close Activity", exact=True)
    composer = page.locator("#input")
    expect(toggle).to_have_attribute("aria-controls", "notes-panel")
    expect(toggle).to_have_attribute("aria-expanded", "false")
    expect(toggle).to_have_accessible_name("Activity log, 105 unread")
    expect(page.locator("#notes-badge")).to_have_text("99+")

    toggle.click()
    expect(toggle).to_have_attribute("aria-expanded", "true")
    expect(toggle).to_have_accessible_name("Activity log, 0 unread")
    expect(close).to_be_focused()
    close.click()
    expect(toggle).to_be_focused()
    expect(toggle).to_have_attribute("aria-expanded", "false")

    toggle.press("Space")
    expect(close).to_be_focused()
    composer.focus()
    page.keyboard.press("Escape")
    expect(toggle).to_be_focused()
    expect(toggle).to_have_attribute("aria-expanded", "false")
    assert calls(page, "interrupt_run") == []
    composer.focus()
    composer.dispatch_event("keydown", {"key": "Escape", "repeat": True, "bubbles": True})
    for ime in ({"isComposing": True}, {"keyCode": 229}):
        composer.dispatch_event("keydown", {"key": "Escape", "bubbles": True, **ime})
    assert calls(page, "interrupt_run") == []
    page.keyboard.press("Escape")
    assert len(calls(page, "interrupt_run")) == 1

    page.evaluate('__interaction.edit()')
    toggle.press("Enter")
    expect(close).to_be_focused()
    composer.focus()
    page.keyboard.press("Escape")
    expect(composer).to_have_value("Editing fixture")
    expect(toggle).to_be_focused()
    composer.focus()
    for ime in ({"isComposing": True}, {"keyCode": 229}):
        composer.dispatch_event("keydown", {"key": "Escape", "bubbles": True, **ime})
        expect(composer).to_have_value("Editing fixture")
    page.keyboard.press("Escape")
    expect(composer).to_have_value("")
    assert len(calls(page, "interrupt_run")) == 1
    page.locator("#stop-btn").click()
    assert len(calls(page, "interrupt_run")) == 2

    toggle.click()
    toggle.click()
    expect(toggle).to_be_focused()
    expect(toggle).to_have_attribute("aria-expanded", "false")
    first = page.get_by_role("button", name="First Session", exact=True)
    second = page.get_by_role("button", name="Second Session", exact=True)
    expect(first).to_have_attribute("aria-current", "true")
    expect(first).to_have_accessible_description("Pinned, Running")
    expect(second).to_have_accessible_description("Paused")
    assert first.evaluate("el=>el.closest('li').tabIndex===-1 && !el.querySelector('input,button')")
    second.press("Space")
    expect(second).to_have_attribute("aria-current", "true")
    expect(second).to_be_focused()
    assert calls(page, "get_session_page")[-1]["id"] == "second"
    first.press("Enter")
    expect(first).to_have_attribute("aria-current", "true")
    assert [r["id"] for r in calls(page, "get_session_page")] == ["second", "first"]
    select = page.get_by_role("checkbox", name="Select Second Session", exact=True)
    select.press("Space")
    expect(select).to_be_checked()
    expect(select).to_be_focused()
    page.keyboard.press("Tab")
    expect(second).to_be_focused()
    page.keyboard.press("Tab")
    menu = page.locator('[data-session-id="second"]').get_by_role("button", name="Session actions")
    expect(menu).to_be_focused()
    page.keyboard.press("Enter")
    expect(page.get_by_role("menu")).to_be_visible()
    assert len(calls(page, "get_session_page")) == 2


def undo(page):
    page.evaluate('''() => {
      __interaction.reveal();
      __interaction.registry("a","Tool A");
      __interaction.registry("b","Tool B");
      __interaction.registry(null,"Legacy Tool");
    }''')
    old = page.locator("#toasts .toast").filter(has_text="retired Tool A").get_by_role("button", name="Undo")
    newest = page.locator("#toasts .toast").filter(has_text="retired Tool B").get_by_role("button", name="Undo")
    legacy = page.locator("#toasts .toast").filter(has_text="Legacy Tool")
    expect(legacy).to_be_visible()
    assert legacy.get_by_role("button", name="Undo").count() == 0
    old.click()
    expect(page.locator("#toasts").get_by_text("Undo is no longer available for that Tool change", exact=True)).to_be_visible()
    newest.evaluate("button=>{button.click();button.dispatchEvent(new MouseEvent('click'));}")
    expect(page.get_by_text("Undone: fixture change", exact=True)).to_be_visible()
    assert [r["change_id"] for r in calls(page, "undo_registry_change_if_current")] == ["a", "b"]
    assert calls(page, "undo_registry_change") == []


def devices(page):
    page.evaluate('''() => {
      __interaction.devices();
      __interaction.reply("disconnect_relay_client",{disconnected:false},{error:"Fixture relay unavailable"},{disconnected:true});
    }''')
    for message, refreshes in [("That browser is already disconnected.", 1), ("Fixture relay unavailable", 1), ("Disconnected", 2)]:
        page.get_by_role("row").get_by_role("button", name="Disconnect", exact=True).click()
        page.get_by_role("dialog").get_by_role("button", name="Disconnect", exact=True).click()
        expect(page.locator("#toasts").get_by_text(message, exact=True)).to_be_visible()
        assert page.evaluate("__interaction.refreshes") == refreshes
        if refreshes == 1:
            assert page.locator("#toasts").get_by_text("Disconnected", exact=True).count() == 0
    assert len(calls(page, "disconnect_relay_client")) == 3


def grants(page, mode):
    page.evaluate("__interaction.approvals()")
    if mode == "all-fail":
        page.evaluate('''__interaction.reply("revoke_grant", {error:"Fixture failure"}, {revoked:false})''')
    elif mode == "partial":
        page.evaluate('''() => {
          __interaction.reply("revoke_grant",{revoked:true,still_trusted:["fs:A"]},{error:"Fixture response lost"});
          __interaction.reply("list_approvals",{error:"Fixture refresh failed"},{error:"Fixture still offline"});
          __interaction.grants=__interaction.grants.filter(g=>g.tool_id!=="A");
        }''')
    page.get_by_role("button", name="Revoke all shown").click()
    page.get_by_role("dialog").get_by_role("button", name="Revoke", exact=True).click()
    region = page.locator("#revocation-feedback")
    table = page.locator("#approvals-table")
    if mode == "all-success":
        expect(page.locator("#toasts").get_by_text("Revoked 2 grants", exact=True)).to_be_visible()
        expect(table).to_contain_text("Nothing approved yet.")
    elif mode == "all-fail":
        expect(region).to_contain_text("2 revocations unconfirmed")
        expect(region).to_contain_text("Tool A · fs:A (always): Fixture failure")
        expect(region).to_contain_text("The daemon did not confirm revocation.")
        assert page.locator("#toasts").get_by_text("Revoked", exact=False).count() == 0
        expect(table.get_by_role("button", name="Revoke")).to_have_count(2)
    else:
        expect(region).to_contain_text("Revoked 1 grant. 1 revocation unconfirmed.")
        expect(region).to_contain_text("Tool B · fs:B (always): Fixture response lost")
        expect(region).to_contain_text("could not be refreshed")
        expect(page.locator("#status-note")).to_contain_text("Fixture refresh failed")
        expect(page.locator("#notes")).to_contain_text("Still allowed without asking by your trusted folders/hosts: fs:A")
        assert table.get_by_text("Tool A").count() == 0
        table.get_by_role("button", name="Revoke").click()
        expect(page.locator("#toasts").get_by_text("Refresh the grants before retrying.", exact=True)).to_be_visible()
        assert len(calls(page, "revoke_grant")) == 2
        region.get_by_role("button", name="Refresh grants").click()
        expect(region).to_contain_text("Check the updated list")
        table.get_by_role("button", name="Revoke").click()
        expect(table).to_contain_text("Nothing approved yet.")
        assert [r["tool_id"] for r in calls(page, "revoke_grant")] == ["A", "B", "B"]


def records(page):
    dialog = page.locator("#ask-backdrop")
    ok = page.locator("#ask-ok")
    error = page.locator("#ask-error")
    page.evaluate('void __interaction.draft("job")')
    task = page.get_by_label("Task", exact=True)
    task.fill("Keep this task")
    page.locator("#ask-body label").filter(has=page.get_by_text("Schedule", exact=True)).locator("select").select_option("once")
    ok.click()
    expect(error).to_have_text("Pick when it runs.")
    expect(task).to_have_value("Keep this task")
    assert calls(page, "add_job") == []
    page.get_by_label("When", exact=True).fill("2027-01-01T10:00")
    page.evaluate('''__interaction.reply("add_job",{error:"Choose another schedule",daemon:true},{pending:true},{next_run:"2027-01-01T10:00:00Z"})''')
    ok.click()
    expect(error).to_have_text("Choose another schedule")
    ok.click()
    expect(ok).to_have_text("Saving…")
    expect(ok).to_be_disabled()
    expect(page.locator("#ask-cancel")).to_be_disabled()
    expect(page.locator("#ask-form")).to_be_focused()
    page.keyboard.press("Tab")
    expect(page.locator("#ask-form")).to_be_focused()
    page.locator("#ask-form").dispatch_event("submit")
    page.keyboard.press("Escape")
    expect(dialog).to_be_visible()
    assert len(calls(page, "add_job")) == 2
    page.evaluate('__interaction.finish({error:"Connection interrupted"})')
    expect(error).to_contain_text("Save was not confirmed")
    expect(ok).to_be_focused()
    expect(task).to_have_value("Keep this task")
    expect(page.get_by_label("When", exact=True)).to_have_value("2027-01-01T10:00")
    ok.click()
    expect(dialog).to_be_hidden()
    assert len(calls(page, "add_job")) == 3

    page.evaluate('void __interaction.draft("job")')
    task.fill("Keep this recurring task")
    page.locator("#ask-body label").filter(has=page.get_by_text("Schedule", exact=True)).locator("select").select_option("cron")
    def fill_weekly_schedule():
        page.evaluate("""() => {
          const preview = {schedule:"weekly", cron:"0 0 * * 1",
            assumptions:["weekly defaults to Monday", "no time specified; using 00:00"],
            next:["2027-01-04T00:00:00Z"]};
          __interaction.reply("preview_schedule", preview, preview);
        }""")
        page.get_by_label("Schedule: plain English or cron (minute hour day month weekday)", exact=True).fill("weekly")
        expect(page.locator("#ask-body").get_by_role("status")).to_contain_text("0 0 * * 1")

    fill_weekly_schedule()
    ok.click()
    expect(page.locator("#ask-title")).to_have_text("Confirm job schedule")
    expect(page.locator("#ask-text")).to_contain_text("weekly defaults to Monday")
    expect(page.locator("#ask-text")).to_contain_text("Resolved cron: 0 0 * * 1")
    assert len(calls(page, "add_job")) == 3
    page.locator("#ask-cancel").click()
    expect(dialog).to_be_hidden()
    assert len(calls(page, "add_job")) == 3

    page.evaluate('void __interaction.draft("job")')
    task.fill("Keep this recurring task")
    page.locator("#ask-body label").filter(has=page.get_by_text("Schedule", exact=True)).locator("select").select_option("cron")
    fill_weekly_schedule()
    ok.click()
    expect(page.locator("#ask-title")).to_have_text("Confirm job schedule")
    page.evaluate('''__interaction.reply("add_job", {
      id:"synthetic-job", next_run:"2027-01-04T00:00:00Z"
    })''')
    ok.click()
    expect(dialog).to_be_hidden()
    jobs = calls(page, "add_job")
    assert len(jobs) == 4
    assert jobs[-1]["cron"] == "weekly"
    previews = calls(page, "preview_schedule")
    assert len(previews) == 4
    assert all(r["schedule"] == "weekly" for r in previews)

    page.evaluate('void __interaction.draft("provider")')
    page.get_by_label("Name", exact=True).fill("fixture")
    page.get_by_label("Base URL", exact=True).fill("https://provider.invalid/")
    key = page.locator("#ask-body input[type=password]")
    key.fill("test-only-secret")
    page.evaluate('''() => {
      window.oldSecret = document.querySelector("#ask-body input[type=password]");
      __interaction.reply("upsert_provider",{error:"Echo: test-only-secret",daemon:true},{provider:"fixture"});
    }''')
    ok.click()
    expect(error).to_contain_text("Check the name, base URL, and key storage")
    expect(key).to_have_value("test-only-secret")
    assert "test-only-secret" not in page.locator("body").inner_text()
    assert page.evaluate('!JSON.stringify(localStorage).includes("test-only-secret") && !JSON.stringify(sessionStorage).includes("test-only-secret")')
    ok.click()
    expect(dialog).to_be_hidden()
    assert page.evaluate("!oldSecret.isConnected && oldSecret.value === ''")
    assert all(r["hasKey"] for r in calls(page, "upsert_provider"))

    page.evaluate('void __interaction.draft("mcp")')
    page.get_by_label("Name", exact=True).fill("fixture")
    page.get_by_label("Environment", exact=True).fill("TOKEN=fixture-only")
    ok.click()
    expect(error).to_have_text("A command is needed.")
    expect(page.get_by_label("Environment", exact=True)).to_have_value("TOKEN=fixture-only")
    page.locator("#ask-body label").filter(has=page.get_by_text("Connect with", exact=True)).locator("select").select_option("http")
    page.get_by_label("Headers", exact=True).fill("Authorization: fixture-only")
    ok.click()
    expect(error).to_have_text("A URL is needed.")
    page.evaluate('window.oldHeaders=document.querySelector("textarea[placeholder^=Header]")')
    page.locator("#ask-cancel").click()
    expect(dialog).to_be_hidden()
    assert page.evaluate("!oldHeaders.isConnected && oldHeaders.value === ''")
    assert calls(page, "add_mcp_server") == []

    page.evaluate('void __interaction.draft("skill")')
    page.get_by_label("Subfolder", exact=True).fill("fixture")
    ok.click()
    expect(error).to_have_text("A source is needed.")
    expect(page.get_by_label("Subfolder", exact=True)).to_have_value("fixture")
    page.get_by_label("Path, zip or git URL", exact=True).fill("/synthetic/path")
    page.evaluate('''__interaction.reply("add_skill",{name:"fixture"})''')
    ok.click()
    expect(dialog).to_be_hidden()
    assert len(calls(page, "add_skill")) == 1

    page.evaluate('void __interaction.draft("role")')
    page.get_by_label("Description", exact=True).fill("Keep this description")
    ok.click()
    expect(error).to_have_text("A Role name is needed.")
    expect(page.get_by_label("Description", exact=True)).to_have_value("Keep this description")
    page.keyboard.press("Escape")
    expect(dialog).to_be_hidden()
    assert calls(page, "upsert_role") == []

    page.evaluate('void __interaction.draft("memory")')
    text = page.locator("#ask-input")
    text.fill("  Synthetic memory  ")
    page.evaluate('''__interaction.reply("upsert_memory",{error:"Fixture validation",daemon:true},{memory:"fixture"})''')
    ok.click()
    expect(error).to_have_text("Fixture validation")
    expect(text).to_have_value("  Synthetic memory  ")
    ok.click()
    expect(dialog).to_be_hidden()
    assert text.input_value() == ""
    assert calls(page, "upsert_memory")[-1]["text"] == "  Synthetic memory  "


def push(page, mode):
    actions = []
    page.expose_function("recordInteraction", lambda action: actions.append(action))
    page.evaluate("mode=>__interaction.push(mode)", mode)
    if mode.startswith("registration-"):
        page.wait_for_function("__interaction.pushSent")
    page.get_by_role("button", name="Disconnect and forget this device").click()
    if mode.startswith("registration-"):
        page.wait_for_function("__interaction.localStarted")
        assert "push_subscribe" in actions and "push_unsubscribe" not in actions, actions
        if mode == "registration-ready":
            page.evaluate("__interaction.finishRegistration()")
        elif mode == "registration-close":
            page.evaluate("__interaction.closePushSocket()")
    expect(page.locator("#pair")).to_be_visible()
    assert page.evaluate("sessionStorage.getItem('formless_secret')") is None
    feedback = page.locator("#pair-error")
    assert "local" in actions and (mode == "offline" or "closed" in actions), actions
    assert "formless-push-rotation-cancel" in actions, actions
    if mode.startswith("registration-"):
        assert "formless-push-rotation-request" in actions, actions
    if mode in ("offline", "timeout", "registration-close", "registration-timeout"):
        expect(feedback).to_contain_text("relay did not confirm removal")
        if mode == "timeout":
            assert "push_unsubscribe" in actions and "relay-ack" not in actions
        else:
            assert "push_unsubscribe" not in actions
    else:
        assert actions.index("push_unsubscribe") < actions.index("relay-ack") < actions.index("closed"), actions
        if mode == "registration-ready":
            assert actions.index("push_subscribe") < actions.index("relay-registered") < actions.index("push_unsubscribe"), actions
        if mode == "local-failure":
            expect(feedback).to_contain_text("Could not confirm that notifications are off in this browser")
            assert "relay did not confirm" not in feedback.inner_text()
        else:
            expect(feedback).to_have_text("")


def action_dialogs(page):
    page.evaluate("__interaction.dialogActions()")
    modal = page.locator("#ask-backdrop")
    edit = page.get_by_role("button", name="Edit", exact=True)
    edit.click()
    field = modal.get_by_role("textbox", name="Queued message")
    expect(field).to_be_focused()
    expect(field).to_have_value("  first\nsecond  ")
    field.fill(" \n ")
    modal.get_by_role("button", name="Save").click()
    expect(modal.get_by_text("Enter a nonempty message.")).to_be_visible()
    expect(field).to_be_focused()
    page.evaluate("__interaction.askFixtureQuestion()")
    expect(field).to_have_value(" \n ")
    field.fill("  first\nsecond  ")
    modal.get_by_role("button", name="Save").click()
    expect(modal.get_by_text("Fixture question")).to_be_visible()
    modal.get_by_role("button", name="Cancel").click()
    expect(modal).to_be_hidden()
    assert calls(page, "edit_queued_if_current") == [
        {"type": "edit_queued_if_current", "session_id": "first", "id": 7, "revision": 12,
         "content": "  first\r\nsecond  "},
    ]

    edit.click()
    expect(field).to_be_focused()
    field.fill("  edited\ntext  ")
    modal.get_by_role("button", name="Save").click()
    expect(modal).to_be_hidden()
    expect(edit).to_be_focused()
    assert calls(page, "edit_queued_if_current")[-1] == {
        "type": "edit_queued_if_current", "session_id": "first", "id": 7, "revision": 12,
        "content": "  edited\ntext  ",
    }
    edit.click()
    field.fill("discard this edit")
    page.keyboard.press("Escape")
    expect(edit).to_be_focused()
    assert len(calls(page, "edit_queued_if_current")) == 2

    edit.click()
    page.evaluate("__interaction.reviseQueued()")
    expect(field).to_be_focused()
    field.fill("stale queue revision")
    modal.get_by_role("button", name="Save").click()
    expect(modal).to_be_hidden()
    assert len(calls(page, "edit_queued_if_current")) == 2

    rating = page.locator("#fixture-actions").get_by_role("button", name="👎")
    rating.click()
    expect(modal.get_by_role("textbox", name="Optional rating comment")).to_be_focused()
    modal.get_by_role("button", name="Cancel").click()
    expect(modal).to_be_hidden()
    assert page.evaluate("__interaction.calls.find(x=>x.type==='rate_run')") == {
        "type": "rate_run", "session_id": "first", "run_id": "run-a", "rating": "bad", "comment": None,
    }

    retry = page.get_by_role("button", name="Retry with…")
    retry.click()
    picker = page.get_by_role("dialog", name="Retry with a model")
    model = picker.get_by_role("combobox", name="Filter models")
    expect(model).to_be_focused()
    expect(picker.get_by_role("button", name="Set as default")).to_have_count(0)
    expect(picker.get_by_role("button", name="Test")).to_have_count(0)
    page.keyboard.press("Escape")
    expect(retry).to_be_focused()
    assert page.evaluate("__interaction.calls.every(x=>x.type!=='retry_run')")
    retry.click()
    model.fill("custom/model")
    model.press("Enter")
    expect(picker).to_have_count(0)
    expect(modal.get_by_text("Earlier Tool effects are not undone and may repeat.", exact=False)).to_be_visible()
    assert not calls(page, "retry_run")
    page.keyboard.press("Escape")
    expect(modal).to_be_hidden()
    assert not calls(page, "retry_run")
    retry.click()
    model.fill("custom/model")
    model.press("Enter")
    modal.get_by_role("button", name="Retry", exact=True).click()
    expect(modal).to_be_hidden()
    assert page.evaluate("__interaction.calls.find(x=>x.type==='retry_run')") == {
        "type": "retry_run", "session_id": "first", "expected_run_id": "run-a", "model": "custom/model",
    }
    assert page.evaluate("__interaction.calls.every(x=>!['set_setting','set_session_model'].includes(x.type))")

    files = page.locator("#fixture-actions").get_by_role("button", name="Files")
    files.click()
    file_dialog = page.get_by_role("dialog", name="Files changed")
    revert = file_dialog.get_by_role("button", name="Revert all")
    revert.click()
    expect(modal.get_by_text("Paths changed since the Run may be skipped.", exact=False)).to_be_visible()
    page.keyboard.press("Escape")
    expect(revert).to_be_focused()
    revert.click()
    page.evaluate("__interaction.reply('rewind_run', {restored:['fixture.txt'],skipped:[]})")
    modal.get_by_role("button", name="Revert all").click()
    expect(file_dialog).to_have_count(0)
    expect(files).to_be_focused()
    assert page.evaluate("__interaction.calls.find(x=>x.type==='rewind_run').run_id") == "run-a"

    retry.click()
    page.evaluate("__interaction.advanceRun()")
    model.fill("stale/model")
    model.press("Enter")
    assert page.evaluate("__interaction.calls.filter(x=>x.type==='retry_run').length") == 1
    edit.click()
    page.evaluate("__interaction.switchFixtureSession()")
    field.fill("stale queue edit")
    modal.get_by_role("button", name="Save").click()
    expect(modal).to_be_hidden()
    assert len(calls(page, "edit_queued_if_current")) == 2

    page.evaluate("__interaction.legacyQueued()")
    edit.click()
    expect(page.get_by_role("alert").filter(has_text="Update the daemon to edit queued messages safely.")).to_be_visible()
    expect(modal).to_be_hidden()
    assert len(calls(page, "edit_queued_if_current")) == 2
    assert not calls(page, "edit_queued")


CASES = {
    "1447-action-dialogs": action_dialogs,
    "2188-undo": undo,
    "2189-push-connected": lambda page: push(page, "connected"),
    "2189-push-offline": lambda page: push(page, "offline"),
    "2189-push-timeout": lambda page: push(page, "timeout"),
    "2189-local-push-failure": lambda page: push(page, "local-failure"),
    "2189-forget-during-registration": lambda page: push(page, "registration-ready"),
    "2189-registration-socket-close": lambda page: push(page, "registration-close"),
    "2189-registration-ack-timeout": lambda page: push(page, "registration-timeout"),
    "2190-relay-disconnect": devices,
    "2191-2193-keyboard": keyboard,
    "2194-grants-all-fail": lambda page: grants(page, "all-fail"),
    "2194-grants-all-success": lambda page: grants(page, "all-success"),
    "2194-grants-partial": lambda page: grants(page, "partial"),
    "2195-drafts": records,
}


def run():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--app", type=Path, default=ROOT/"web/app.js")
    parser.add_argument("--case", choices=CASES, action="append")
    args = parser.parse_args()
    source = args.app.read_text()
    end = source.rfind("\n})();")
    assert end > 0
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), functools.partial(Quiet, directory=str(ROOT/"web")))
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        with sync_playwright() as playwright:
            browser = playwright.chromium.launch(executable_path=chromium_executable(playwright), headless=True)
            for name in args.case or CASES:
                context = browser.new_context(viewport={"width": 1280, "height": 900}, service_workers="block")
                page = context.new_page()
                page.set_default_timeout(5000)
                errors = []
                page.on("pageerror", lambda error: errors.append(str(error)))
                page.route("**/app.js*", lambda route: route.fulfill(
                    status=200, content_type="text/javascript", body=source[:end] + HOOK + source[end:]))
                page.goto(f"http://127.0.0.1:{server.server_port}/")
                page.wait_for_function("window.__interaction !== undefined")
                CASES[name](page)
                assert not errors, errors
                context.close()
                print("PASS", name, flush=True)
            browser.close()
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=5)


if __name__ == "__main__":
    run()
