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
            Object.assign(S, {current:"capture", storageScope:"test", daemonOnline:true, channel:{}});
            window.uploadFrames = [];
            const attachments = [];
            let current;
            request = async frame => {
              uploadFrames.push(frame);
              if (frame.type === "ping") return {features:["durable_outbox_v1"]};
              if (frame.type === "list_pending_attachments") return {attachments, attachment_limits:
                {max_file_bytes:20*1024*1024,max_total_bytes:32*1024*1024,max_count:8}};
              if (frame.type === "attach_begin") {
                current = {id:"file-" + attachments.length,name:frame.name,mime:frame.mime,bytes:frame.bytes};
                return {upload_id:"upload",chunk_bytes:262144};
              }
              if (frame.type === "attach_finish") { attachments.push(current); return current; }
              return {};
            };
            enqueueOutbox = async (sid, text, mode, options) => {
              window.sentFixture = {sid,text,mode,options}; return {status:"queued"};
            };
            flushOutbox = async () => {};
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

        red, blue = image_file("red.png", (255,0,0)), image_file("blue.png", (0,0,255))
        open_sheet()
        photos = dialog.get_by_label("Add page photos")
        photos.set_input_files([red, blue, red])
        page.wait_for_function("document.querySelectorAll('.capture-sheet li').length === 3")
        rows = dialog.get_by_role("listitem")
        rows.nth(2).get_by_role("button", name="Remove page").click()
        rows.nth(1).get_by_role("button", name="Move up").click()
        assert "blue.png" in rows.nth(0).inner_text()
        dialog.get_by_role("button", name="Attach ordered PDF").click()
        page.wait_for_function("getDraftFiles().includes('scan.pdf')")

        page.evaluate("""() => { window.BarcodeDetector = class {
          async detect() { return [{rawValue:"fixture-code"}]; }
        }; }""")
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
        page.get_by_role("button", name="Send", exact=True).click()
        page.wait_for_function("!!window.sentFixture")
        sent = page.evaluate("sentFixture")
        assert sent["sid"] == "capture" and sent["text"] == "left fixture-coderight"
        assert len(sent["options"]["expectedAttachments"]) == 3, sent
        frames = page.evaluate("uploadFrames")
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
        assert not errors, errors
        print("PASS microphone WAV, playback, scan ordering and PDF xref, barcode insertion, note, local staging and attachment upload")
        browser.close()
finally:
    server.shutdown()
    server.server_close()
    thread.join()
