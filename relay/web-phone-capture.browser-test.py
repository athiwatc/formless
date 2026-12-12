"""Phone capture from microphone and camera fixtures to the ordinary attachment pipeline."""
import base64
import functools
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
import struct
import threading
import zlib

from playwright.sync_api import sync_playwright
from browser_fixture import chromium_executable


class Quiet(SimpleHTTPRequestHandler):
    def log_message(self, *_):
        pass


def image_file(name, rgb):
    def chunk(tag, data):
        return struct.pack(">I", len(data)) + tag + data + struct.pack(">I", zlib.crc32(tag + data))
    png = (b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", 8, 8, 8, 2, 0, 0, 0))
           + chunk(b"IDAT", zlib.compress((b"\x00" + bytes(rgb) * 8) * 8)) + chunk(b"IEND", b""))
    return {"name": name, "mimeType": "image/png", "buffer": png}


root = Path(__file__).resolve().parent / "web"
server = ThreadingHTTPServer(("127.0.0.1", 0), functools.partial(Quiet, directory=str(root)))
thread = threading.Thread(target=server.serve_forever, daemon=True)
thread.start()
try:
    with sync_playwright() as playwright:
        browser = playwright.chromium.launch(executable_path=chromium_executable(playwright),
            args=["--use-fake-ui-for-media-stream", "--use-fake-device-for-media-stream"])
        page = browser.new_page(**playwright.devices["Pixel 5"], permissions=["microphone"], service_workers="block")
        errors = []
        page.on("pageerror", lambda error: errors.append(str(error)))
        source = (root / "app.js").read_text()
        end = source.rindex("\n})();")
        fixture = r"""
          window.prepareCapture = () => {
            $("app").classList.remove("hidden");
            $("view-chat").classList.remove("hidden");
            $("pair").classList.add("hidden");
            Object.assign(S, {current:"capture", storageScope:"test", daemonOnline:true, channel:{}, local:true});
            window.uploadFrames = [];
            window.dispatched = [];
            slash = cmd => dispatched.push(cmd);
            const attachments = [];
            let current;
            request = async frame => {
              uploadFrames.push(frame);
              if (frame.type === "ping") return {features:["durable_outbox_v1"]};
              if (frame.type === "list_pending_attachments") return {attachments:structuredClone(attachments), attachment_limits:
                {max_file_bytes:20*1024*1024,max_total_bytes:32*1024*1024,max_count:8}};
              if (frame.type === "attach_begin") {
                if (frame.name === window.failUpload) {
                  window.failUpload = null;
                  throw new Error("Simulated attachment failure");
                }
                current = {id:"file-" + attachments.length,name:frame.name,mime:frame.mime,bytes:frame.bytes};
                return {upload_id:"upload",chunk_bytes:262144};
              }
              if (frame.type === "attach_finish") {
                // A different tab persisted its draft, but the storage event
                // has not reached this tab yet.
                if (window.newerDraft) prefs.set(draftStorageKey("test", "capture"), window.newerDraft);
                attachments.push(current);
                return current;
              }
              if (frame.type === "send_outbox_message") {
                if (window.loseAck) {
                  window.loseAck = false;
                  throw new Error("Simulated lost reply");
                }
                attachments.length = 0;
                return {accepted:true};
              }
              return {};
            };
            window.outboxState = () => loadOutbox("test");
            window.idle = () => !S.submitting.size && !S.outboxFlushing;
            window.retry = () => flushOutbox();
            window.getDraftFiles = () => S.captureDrafts?.get(sessionCacheKey("test","capture"))?.map(item => item.file.name) || [];
            renderComposer();
          };
        """
        page.route("**/app.js*", lambda route: route.fulfill(content_type="text/javascript", body=source[:end]+fixture+source[end:]))
        page.goto(f"http://127.0.0.1:{server.server_port}/")
        page.evaluate("prepareCapture()")

        def open_sheet():
            page.get_by_role("button", name="Capture voice, document or barcode").click()

        open_sheet()
        dialog = page.get_by_role("dialog", name="Capture")
        assert dialog.get_by_role("button", name="Record voice note").evaluate("el => el === document.activeElement")
        page.keyboard.press("Escape")
        assert page.locator("#capture-btn").evaluate("el => el === document.activeElement")
        open_sheet()
        page.evaluate("""() => { window.originalMedia = navigator.mediaDevices.getUserMedia.bind(navigator.mediaDevices);
          navigator.mediaDevices.getUserMedia = async () => { throw new DOMException("Denied", "NotAllowedError"); };
        }""")
        dialog.get_by_role("button", name="Record voice note").click()
        dialog.get_by_text("Permission denied.", exact=False).wait_for()
        page.evaluate("() => { navigator.mediaDevices.getUserMedia = originalMedia; }")
        dialog.get_by_role("button", name="Record voice note").click()
        stop = dialog.get_by_role("button", name="Stop recording")
        stop.wait_for()
        page.wait_for_timeout(700)
        stop.click()
        page.locator("#capture-drafts audio").wait_for()
        assert page.evaluate("getDraftFiles()") == ["voice-note.wav"]
        assert page.locator("#capture-drafts").inner_text().find("s") >= 0
        assert page.locator("#capture-drafts audio").evaluate("a => a.duration > 0")

        # Keep a blank caption local: a tab reload drops the capture, not a
        # persistent filename in the shared Session draft.
        assert page.locator("#input").input_value() == ""
        red, blue = image_file("red" * 70 + ".png", (255,0,0)), image_file("blue.png", (0,0,255))
        page.set_viewport_size({"width":320, "height":640})
        page.evaluate("document.documentElement.style.fontSize='32px'")
        open_sheet()
        photos = dialog.get_by_label("Add page photos")
        photos.set_input_files([red, blue, red])
        page.wait_for_function("document.querySelectorAll('.capture-sheet li').length === 3")
        rows = dialog.get_by_role("listitem")
        sheet = dialog.locator(".capture-sheet")
        assert sheet.evaluate("el => el.scrollWidth <= el.clientWidth + 1"), "long photo names should wrap"
        rows.nth(2).get_by_role("button", name="Remove page").press("Enter")
        assert rows.nth(1).get_by_role("button", name="Remove page").evaluate("el => el === document.activeElement")
        rows.nth(1).get_by_role("button", name="Move up").press("Enter")
        assert rows.nth(0).get_by_role("button", name="Move up").evaluate("el => el === document.activeElement")
        assert "blue.png" in rows.nth(0).inner_text()
        dialog.get_by_role("button", name="Attach ordered PDF").click()
        page.wait_for_function("getDraftFiles().includes('scan.pdf')")

        page.evaluate("""() => { window.BarcodeDetector = class {
          async detect() { return [{rawValue:window.fixtureCode || "fixture-code"}]; }
        }; }""")
        page.evaluate("window.fixtureCode='abc'.repeat(128)")
        open_sheet()
        dialog.get_by_label("Scan a code from a photo").set_input_files(red)
        dialog.get_by_role("button", name="Attach as note").wait_for()
        assert sheet.evaluate("el => el.scrollWidth <= el.clientWidth + 1"), "long codes should wrap"
        dialog.get_by_role("button", name="Attach as note").click()
        page.locator("#capture-drafts button").last.press("Enter")
        assert page.locator("#capture-drafts button").last.evaluate("el => el === document.activeElement")
        assert page.locator("#input").input_value() == ""
        page.evaluate("window.fixtureCode=''; document.documentElement.style.fontSize=''")
        page.set_viewport_size(playwright.devices["Pixel 5"]["viewport"])
        page.locator("#input").fill("left right")
        page.locator("#input").evaluate("el => el.setSelectionRange(5,5)")
        open_sheet()
        dialog.get_by_label("Scan a code from a photo").set_input_files(red)
        dialog.get_by_role("button", name="Insert barcode").click()
        assert page.locator("#input").input_value() == "left fixture-coderight"
        open_sheet()
        dialog.get_by_label("Scan a code from a photo").set_input_files(red)
        dialog.get_by_role("button", name="Attach as note").click()
        # Let the ordinary 300 ms composer forecast debounce finish. Scans
        # must stay local even if the user pauses before pressing Send.
        page.wait_for_timeout(600)
        assert not page.evaluate("uploadFrames.some(f=>f.type.startsWith('attach_'))")
        assert not page.evaluate("""uploadFrames.some(f=>f.type==='forecast_run' &&
            (f.input.draft.includes('fixture-code') || f.input.draft==='voice-note.wav'))""")
        # Queue cannot carry pending attachments. It must not upload or
        # discard the local files, nor add a failed item to the real outbox.
        page.locator("#input").press("Control+Enter")
        page.wait_for_function("idle()")
        assert not page.evaluate("uploadFrames.some(f=>f.type.startsWith('attach_')) || outboxState().length")
        assert page.evaluate("getDraftFiles()") == ["voice-note.wav", "scan.pdf", "barcode.txt"]
        send = page.get_by_role("button", name="Send", exact=True)
        page.evaluate("window.failUpload='barcode.txt'")
        send.click()
        page.wait_for_function("idle() && !window.failUpload")
        assert page.evaluate("getDraftFiles()") == ["barcode.txt"]
        assert page.locator("#input").input_value() == "left fixture-coderight"
        assert not page.evaluate("outboxState().length || uploadFrames.some(f=>f.type==='send_outbox_message')")
        page.evaluate("window.loseAck=true")
        send.click()
        page.wait_for_function("idle() && !window.loseAck")
        assert page.evaluate("getDraftFiles()") == []
        assert page.evaluate("outboxState().length===1 && outboxState()[0].status==='queued'")
        page.evaluate("retry()")
        assert page.evaluate("outboxState().length") == 0
        frames = page.evaluate("uploadFrames")
        sent = [f for f in frames if f["type"] == "send_outbox_message"]
        assert len(sent) == 2 and sent[0] == sent[1], "retry must reuse the exact same durable message"
        assert sent[0]["session_id"] == "capture" and sent[0]["content"] == "left fixture-coderight"
        assert [a["name"] for a in sent[0]["expected_attachments"]] == ["voice-note.wav", "scan.pdf", "barcode.txt"]
        assert [f["name"] for f in frames if f["type"] == "attach_begin"] == [
            "voice-note.wav", "scan.pdf", "barcode.txt", "barcode.txt"
        ], "only the failed capture may be uploaded again"
        uploads, pending = {}, None
        for frame in frames:
            if frame["type"] == "attach_begin":
                pending = uploads[frame["name"]] = bytearray()
            elif frame["type"] == "attach_chunk":
                pending.extend(base64.b64decode(frame["data_b64"]))
        assert uploads["voice-note.wav"][:4] == b"RIFF" and uploads["voice-note.wav"][8:12] == b"WAVE"
        assert uploads["barcode.txt"] == b"fixture-code"
        pdf = uploads["scan.pdf"]
        assert pdf.startswith(b"%PDF-1.4") and b"/Count 2" in pdf
        xref = int(pdf.rsplit(b"startxref\n", 1)[1].splitlines()[0])
        table = pdf[xref:].splitlines()
        assert table[:2] == [b"xref", b"0 9"]
        for number, row in enumerate(table[3:11], start=1):
            assert pdf[int(row[:10]):].startswith(f"{number} 0 obj".encode())
        colors = []
        import re
        for match in re.finditer(rb"/DCTDecode /Length (\d+) >>\nstream\n", pdf):
            jpg = pdf[match.end():match.end()+int(match.group(1))]
            colors.append(page.evaluate("""async data => {
              const img = new Image(); img.src = "data:image/jpeg;base64," + data; await img.decode();
              const canvas = document.createElement("canvas"), ctx = canvas.getContext("2d");
              ctx.drawImage(img,0,0); return [...ctx.getImageData(0,0,1,1).data].slice(0,3);
            }""", base64.b64encode(jpg).decode()))
        assert len(colors) == 2 and colors[0][2] > 240 and colors[1][0] > 240, colors
        # Editing a scan must not turn its leading slash into a command.
        composer = page.locator("#input")
        page.evaluate("window.fixtureCode='/sample-code'")
        for mode in ["send", "queue", "clear"]:
            open_sheet()
            dialog.get_by_label("Scan a code from a photo").set_input_files(red)
            dialog.get_by_role("button", name="Insert barcode").click()
            assert composer.input_value() == "/sample-code"
            if mode == "clear":
                composer.fill("")
                composer.fill("/sample-manual")
                send.click()
                assert page.evaluate("dispatched") == ["sample-manual"]
                break
            composer.fill("/sample-code caption")
            if mode == "queue":
                composer.press("Control+Enter")
            else:
                send.click()
            page.wait_for_function("idle()")
            assert page.evaluate("dispatched") == []
            sent = page.evaluate("uploadFrames.filter(f=>f.type==='send_outbox_message').at(-1)")
            assert sent["mode"] == mode and sent["content"] == "/sample-code caption", sent
            assert composer.input_value() == ""
        page.evaluate("window.fixtureCode=''")
        # Removing the last capture leaves neither a phantom file caption
        # nor focus on a disconnected button. Empty captions still send.
        assert page.locator("#input").input_value() == ""
        for action in ["remove", "send", "another tab"]:
            open_sheet()
            dialog.get_by_label("Scan a code from a photo").set_input_files(red)
            dialog.get_by_role("button", name="Attach as note").click()
            assert page.locator("#input").input_value() == ""
            if action == "remove":
                page.locator("#capture-drafts button").press("Enter")
                assert page.locator("#input").evaluate("el => el === document.activeElement && el.value === ''")
            else:
                latest = "Newer draft from another tab" if action == "another tab" else ""
                page.evaluate("value => window.newerDraft = value", latest)
                send.click()
                page.wait_for_function("idle() && !getDraftFiles().length")
                assert page.evaluate("uploadFrames.filter(f=>f.type==='send_outbox_message').at(-1).content") == "barcode.txt"
                assert page.locator("#input").input_value() == latest
                assert page.evaluate("JSON.parse(localStorage.getItem('formless.draft:test:capture')) || ''") == latest
        assert not errors, errors
        print("PASS microphone WAV, playback, scan ordering and PDF xref, barcode, focus, wrapping, captions, upload and durable retries")
        browser.close()
finally:
    server.shutdown()
    server.server_close()
    thread.join()
