#!/usr/bin/env python3
"""The web client in a real browser (Chromium) against a real server.

usage: browser-test.py PATH-TO-TEBEKTALK WORKDIR

Needs playwright with chromium installed. Two people (two browser contexts)
use the client at once; the server is restarted in the middle to check that
the client reconnects and catches up.
"""
import base64, json, os, re, shutil, subprocess, sys, time, urllib.error, urllib.request

from playwright.sync_api import expect, sync_playwright

binary, work = sys.argv[1], sys.argv[2]
# The avatar face-tracking kit (tools/fetch-avatar-kit.sh), when given.
AVATAR_KIT = os.environ.get("AVATAR_KIT")
PORT = 18384
STUN_PORT = 18478
SITE_PORT = 18500
SITE = f"http://127.0.0.1:{SITE_PORT}"  # a company website on another origin
SMTP_PORT = 18525
MAILS = []


def smtp_server():
    """Accepts mail like a provider would, and keeps it in MAILS."""
    import socket, threading
    srv = socket.socket()
    srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    srv.bind(("127.0.0.1", SMTP_PORT))
    srv.listen()

    def handle(c):
        f = c.makefile("rb")
        c.sendall(b"220 test\r\n")
        while True:
            line = f.readline()
            if not line:
                return
            up = line.upper()
            if up.startswith(b"DATA"):
                c.sendall(b"354 go\r\n")
                data = b""
                while (l := f.readline()) != b".\r\n":
                    data += l
                MAILS.append(data.decode())
                c.sendall(b"250 ok\r\n")
            elif up.startswith(b"QUIT"):
                c.sendall(b"221 bye\r\n")
                return
            else:
                c.sendall(b"250 ok\r\n")

    def loop():
        while True:
            c, _ = srv.accept()
            threading.Thread(target=handle, args=(c,), daemon=True).start()
    threading.Thread(target=loop, daemon=True).start()


smtp_server()
BASE = f"http://127.0.0.1:{PORT}"
shutil.rmtree(work, ignore_errors=True)
os.makedirs(work)
results = []


def annotate(text):
    """A CI annotation: readable through the API even where logs are not."""
    if os.environ.get("GITHUB_ACTIONS"):
        enc = text.replace("%", "%25").replace("\r", "%0D").replace("\n", "%0A")
        print(f"::error::{enc[:4000]}", flush=True)


def check(name, cond):
    results.append(bool(cond))
    print(("ok   " if cond else "FAIL ") + name, flush=True)
    if not cond:
        annotate("FAIL " + name)


def run(args, stdin=None):
    r = subprocess.run([binary, *args, "--data", work], input=stdin, text=True, capture_output=True)
    assert r.returncode == 0, (args, r.stderr)


def serve():
    p = subprocess.Popen([binary, "serve", "--data", work, "--listen", f"127.0.0.1:{PORT}",
                          "--stun", f"127.0.0.1:{STUN_PORT}",
                          "--inquiry-email", "sales@example.com", "--inquiry-from", "noreply@example.com",
                          "--widget-origins", SITE,
                          *(["--avatar-kit", AVATAR_KIT] if AVATAR_KIT else [])],
                         env=dict(os.environ, TEBEKTALK_SMTP=f"smtp://127.0.0.1:{SMTP_PORT}"),
                         stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    for _ in range(100):
        try:
            urllib.request.urlopen(BASE + "/", timeout=1)
            return p
        except OSError:
            time.sleep(0.05)
    raise SystemExit("server did not start")


def call(method, path, body=None, token=None):
    req = urllib.request.Request(BASE + path, method=method,
                                 data=json.dumps(body).encode() if body is not None else None)
    req.add_header("content-type", "application/json")
    if token:
        req.add_header("authorization", f"Bearer {token}")
    with urllib.request.urlopen(req, timeout=5) as r:
        return json.loads(r.read() or b"{}")


run(["user", "add", "ana", "--display-name", "Ana Kim"], "password-123\n")
run(["user", "add", "ben", "--display-name", "Ben Lee"], "password-123\n")
run(["user", "add", "boss", "--role", "admin", "--display-name", "The Boss"], "password-123\n")
server = serve()

T = 8000  # ms


def poll(page, expr, timeout_ms=20000):
    """wait_for_function polls with eval, which the page's CSP refuses;
    evaluate does not."""
    end = time.time() + timeout_ms / 1000
    while time.time() < end:
        if page.evaluate(expr):
            return
        time.sleep(0.2)
    raise AssertionError(f"not true in time: {expr}")


def sign_in(page, name, password="password-123"):
    page.goto(BASE + "/")
    page.fill("#login-name", name)
    page.fill("#login-password", password)
    page.click("#login-form button[type=submit]")


try:
    with sync_playwright() as pw:
        # Local addresses instead of mDNS names, which a CI runner may not
        # resolve; the STUN server still adds its own candidate.
        browser = pw.chromium.launch(args=["--disable-features=WebRtcHideLocalIpsWithMdns",
                                               "--use-fake-ui-for-media-stream", "--use-fake-device-for-media-stream"])
        a = browser.new_context().new_page()
        b = browser.new_context().new_page()
        errors = []
        for p in (a, b):
            p.on("pageerror", lambda e: errors.append(str(e)))
            # MediaPipe's runtime logs its progress (INFO, warnings) as
            # console errors; those are not the client's.
            p.on("console", lambda m: errors.append(m.text)
                 if m.type == "error" and "/avatar-kit/" not in (m.location or {}).get("url", "") else None)

        sign_in(a, "ana", "wrong-password")
        expect(a.locator("#login-error")).to_have_text("wrong name or password", timeout=T)
        check("wrong password shows an error", True)

        sign_in(a, "ana")
        expect(a.locator("#me")).to_have_text("Ana Kim", timeout=T)
        sign_in(b, "ben")
        expect(b.locator("#me")).to_have_text("Ben Lee", timeout=T)
        check("both sign in", True)

        # Web Push: the switch shows, and the service worker is served and
        # registers (a real push service is not reachable from CI).
        expect(a.locator("#notify")).to_have_text("Notifications off", timeout=T)
        ok = a.evaluate("navigator.serviceWorker.register('/sw.js').then(r => r.scope === location.origin + '/')")
        check("notification switch shows; service worker registers for the whole site", ok)

        # ana creates a channel; ben sees it appear live under "Other channels"
        a.click("#new-channel-toggle")
        a.fill("#new-channel-name", "general")
        a.click("#new-channel button[type=submit]")
        expect(a.locator("#channel-title")).to_have_text("# general", timeout=T)
        b_link = b.locator("#browse a", has_text="# general")
        expect(b_link).to_be_visible(timeout=T)
        check("new public channel shows up for others without reload", True)

        b_link.click()
        expect(b.locator("#join")).to_be_visible(timeout=T)
        b.click("#join")
        expect(b.locator("#composer")).to_be_visible(timeout=T)
        expect(b.locator("#channels a", has_text="# general")).to_be_visible(timeout=T)
        expect(a.locator("#channel-members")).to_have_text("2 members", timeout=T)
        check("join; member count updates for the other person", True)

        # live message, Korean text, Enter to send
        a.fill("#compose", "안녕하세요, 서버가 잘 됩니다")
        a.press("#compose", "Enter")
        expect(b.locator("#messages .body", has_text="안녕하세요, 서버가 잘 됩니다")).to_be_visible(timeout=T)
        expect(a.locator("#messages li.pending")).to_have_count(0, timeout=T)
        check("message arrives live on the other side (Korean, Enter)", True)

        # Shift+Enter is a newline, not send
        a.fill("#compose", "line one")
        a.press("#compose", "Shift+Enter")
        a.type("#compose", "line two")
        check("Shift+Enter does not send", a.locator("#compose").input_value() == "line one\nline two")
        a.press("#compose", "Enter")
        expect(b.locator("#messages .body", has_text="line two")).to_have_text("line one\nline two", timeout=T)

        # message text is never interpreted as HTML
        evil = '<img src=x onerror="document.title=\'pwned\'"><b>bold</b>'
        a.fill("#compose", evil)
        a.press("#compose", "Enter")
        expect(b.locator("#messages .body", has_text="onerror")).to_have_text(evil, timeout=T)
        check("markup in a message is shown as text", b.locator("#messages img, #messages b").count() == 0
              and b.title() != "pwned")

        # "… is typing": shown to ben while ana writes, gone when it is sent.
        # Typed at a person's pace: the first note may fall within 2 s of the
        # one from the message just sent, and the server drops it; the next,
        # 3 s on, goes out.
        a.type("#compose", "writing", delay=500)
        expect(b.locator("#typing")).to_have_text("Ana Kim is typing…", timeout=T)
        check("the other side sees who is typing", a.locator("#typing").inner_text() == "")
        a.press("#compose", "Enter")
        expect(b.locator("#messages .body", has_text="writing")).to_be_visible(timeout=T)
        expect(b.locator("#typing")).to_have_text("", timeout=T)
        check("typing line clears when the message arrives", True)

        # DM: ana opens one with ben; it appears in ben's list
        a.select_option("#new-dm-user", label="Ben Lee")
        a.click("#new-dm button[type=submit]")
        expect(a.locator("#channel-title")).to_have_text("Ben Lee", timeout=T)
        a.fill("#compose", "just between us")
        a.press("#compose", "Enter")
        dm_link = b.locator("#dms a", has_text="Ana Kim")
        expect(dm_link).to_be_visible(timeout=T)
        expect(dm_link).to_have_class("unread", timeout=T)
        check("DM appears for the other person, marked unread", True)
        dm_link.click()
        expect(b.locator("#messages .body", has_text="just between us")).to_be_visible(timeout=T)
        expect(dm_link).not_to_have_class("unread", timeout=T)
        check("opening clears unread", True)

        # restart the server; a message posted meanwhile reaches ben after reconnect
        token = call("POST", "/api/login", {"name": "ana", "password": "password-123"})["token"]
        dm_id = int(dm_link.get_attribute("data-channel"))
        server.terminate()
        server.wait()
        expect(b.locator("#conn")).to_have_text("Reconnecting…", timeout=T)
        server = serve()
        call("POST", "/api/messages", {"channel_id": dm_id, "body": "sent while you were away"}, token)
        expect(b.locator("#messages .body", has_text="sent while you were away")).to_be_visible(timeout=40000)
        expect(b.locator("#conn")).to_have_text("", timeout=T)
        check("client reconnects after a server restart and catches up", True)
        check("no duplicate after reconnect",
              b.locator("#messages .body", has_text="just between us").count() == 1)

        # history: more than one page, "Load older"
        general = int(a.locator("#channels a", has_text="# general").get_attribute("data-channel"))
        for i in range(60):
            call("POST", "/api/messages", {"channel_id": general, "body": f"bulk {i:02}"}, token)
        b2 = browser.new_context().new_page()
        sign_in(b2, "ben")
        b2.locator("#channels a", has_text="# general").click()
        expect(b2.locator("#messages .body", has_text="bulk 59")).to_be_visible(timeout=T)
        expect(b2.locator("#older")).to_be_visible(timeout=T)
        check("first page excludes the oldest", b2.locator("#messages .body", has_text="안녕하세요").count() == 0)
        b2.click("#older")
        expect(b2.locator("#messages .body", has_text="안녕하세요")).to_be_visible(timeout=T)
        expect(b2.locator("#older")).to_be_hidden(timeout=T)
        bodies = b2.locator("#messages .body").all_inner_texts()
        check("history is in order without gaps", bodies.index("bulk 00") < bodies.index("bulk 59")
              and len([x for x in bodies if x.startswith("bulk")]) == 60)
        # b2 is ben too: left open on general it would mark later messages
        # read for ben everywhere (as it should), which the next steps check.
        b2.context.close()

        # mention: ben is elsewhere (the DM), so general gets a mention badge
        a.locator("#channels a", has_text="# general").click()
        expect(a.locator("#channel-title")).to_have_text("# general", timeout=T)
        a.fill("#compose", "@ben could you check the deploy?")
        a.press("#compose", "Enter")
        b_general = b.locator("#channels a", has_text="# general")
        expect(b_general.locator(".badge")).to_have_text("1", timeout=T)
        check("a mention shows a badge on the channel", True)
        b_general.click()
        mention = b.locator("#messages li", has=b.locator(".body", has_text="could you check"))
        expect(mention.locator(".mention.me")).to_have_text("@ben", timeout=T)
        expect(b_general.locator(".badge")).to_have_count(0, timeout=T)
        check("the mention is highlighted; opening the channel clears the badge", True)
        mid = mention.get_attribute("data-id")
        # by id: the text changes below
        a_root = a.locator(f'#messages li[data-id="{mid}"]')
        b_msg = b.locator(f'#messages li[data-id="{mid}"]')
        b3 = browser.new_context().new_page()
        sign_in(b3, "ben")
        expect(b3.locator("#me")).to_have_text("Ben Lee", timeout=T)
        b3_general = b3.locator("#channels a", has_text="# general")
        expect(b3_general).to_be_visible(timeout=T)
        b3.wait_for_timeout(500)
        check("the read position is kept on the server (another device sees it read)",
              b3_general.locator(".badge").count() == 0 and "unread" not in (b3_general.get_attribute("class") or ""))

        # muting general on one device shows on ben's other device, live
        expect(b.locator("#channel-notify")).to_be_visible(timeout=T)
        b.select_option("#channel-notify", "mute")
        expect(b_general).to_have_class(re.compile(r"\bmuted\b"), timeout=T)
        expect(b3_general).to_have_class(re.compile(r"\bmuted\b"), timeout=T)
        check("muting a channel is kept on the server and reaches the other device", True)
        b.select_option("#channel-notify", "default")
        expect(b3_general).not_to_have_class(re.compile(r"\bmuted\b"), timeout=T)
        b3.context.close()

        # thread: ben replies; ana sees the reply count and the reply live
        mention.hover()
        mention.locator("button.reply").click()
        expect(b.locator("#thread")).to_be_visible(timeout=T)
        b.fill("#thread-compose", "on it, 확인해 볼게요")
        b.press("#thread-compose", "Enter")
        expect(b.locator("#thread-messages .body", has_text="on it")).to_be_visible(timeout=T)
        expect(a_root.locator("button.replies")).to_have_text("1 reply", timeout=T)
        check("reply count appears on the root for the other person", True)
        check("the reply stays out of the channel", b.locator("#messages .body", has_text="on it").count() == 0)
        a_root.locator("button.replies").click()
        expect(a.locator("#thread-messages .body", has_text="확인해 볼게요")).to_be_visible(timeout=T)
        a.fill("#thread-compose", "thanks!")
        a.press("#thread-compose", "Enter")
        expect(b.locator("#thread-messages .body", has_text="thanks!")).to_be_visible(timeout=T)
        expect(a_root.locator("button.replies")).to_have_text("2 replies", timeout=T)
        check("replies arrive live in an open thread", True)
        b.click("#thread-close")
        expect(b.locator("#thread")).to_be_hidden(timeout=T)

        # reactions
        b_msg.hover()
        b_msg.locator("button.react").click()
        b_msg.locator("button.pick", has_text="👍").click()
        a_chip = a_root.locator("button.reaction", has_text="👍")
        expect(a_chip).to_have_text("👍 1", timeout=T)
        a_chip.click()
        expect(b_msg.locator("button.reaction", has_text="👍")).to_have_text("👍 2", timeout=T)
        expect(a_root.locator("button.reaction.mine")).to_have_count(1, timeout=T)
        check("reactions show up live and toggle per person", True)
        a_root.locator("button.reaction", has_text="👍").click()
        expect(b_msg.locator("button.reaction", has_text="👍")).to_have_text("👍 1", timeout=T)

        # edit and delete
        a_root.hover()
        a_root.locator("button.edit").click()
        a.fill("#messages .edit-box", "@ben could you check the deploy now?")
        a.press("#messages .edit-box", "Enter")
        expect(b_msg.locator(".body")).to_have_text("@ben could you check the deploy now?", timeout=T)
        expect(b_msg.locator(".edited")).to_be_visible(timeout=T)
        check("an edit shows up for the other person, marked edited", True)
        b_msg.hover()
        check("only the author is offered edit", b_msg.locator("button.edit").count() == 0)
        a.on("dialog", lambda d: d.accept())
        a_root.hover()
        a_root.locator("button.delete").click()
        expect(b_msg.locator(".body")).to_have_text("This message was deleted.", timeout=T)
        expect(b_msg.locator("button.replies")).to_have_text("2 replies", timeout=T)
        check("deletion leaves a trace and keeps the thread", True)

        # search: Korean word inside a longer form, then a reply in a thread
        a.fill("#search-input", "서버")
        a.press("#search-input", "Enter")
        hit = a.locator("#search-results li", has_text="잘 됩니다")
        expect(hit).to_be_visible(timeout=T)
        expect(hit.locator("mark")).to_have_text("서버", timeout=T)
        check("search finds 서버 inside 서버가, marked", True)
        a.fill("#search-input", "볼게요")
        a.press("#search-input", "Enter")
        hit = a.locator("#search-results li", has_text="확인해 볼게요")
        expect(hit).to_be_visible(timeout=T)
        expect(hit.locator(".where")).to_have_text("# general · in a thread", timeout=T)
        hit.click()
        expect(a.locator("#thread-messages .body", has_text="확인해 볼게요")).to_be_visible(timeout=T)
        expect(a.locator("#search")).to_be_hidden(timeout=T)
        check("a search result opens its thread", True)
        a.fill("#search-input", "없는단어입니다")
        a.press("#search-input", "Enter")
        expect(a.locator("#search-status")).to_have_text("No messages found.", timeout=T)
        a.fill("#search-input", "a")
        a.press("#search-input", "Enter")
        expect(a.locator("#search-status")).to_have_text("search: use a word of at least two characters", timeout=T)
        check("empty and too-short searches say so", True)
        a.click("#search-close")

        # files: an image shown inline, another file as a download link
        png = base64.b64decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==")
        a.set_input_files("#composer input[type=file]", files=[
            {"name": "점.png", "mimeType": "image/png", "buffer": png},
            {"name": "회의록 1.txt", "mimeType": "text/plain", "buffer": "회의록 내용".encode()},
        ])
        expect(a.locator("#composer .chip")).to_have_count(2, timeout=T)
        a.fill("#compose", "첨부합니다")
        a.press("#compose", "Enter")
        msg = b.locator("#messages li", has=b.locator(".body", has_text="첨부합니다"))
        img = msg.locator(".files img")
        expect(img).to_be_visible(timeout=T)
        b.wait_for_function("img => img.complete && img.naturalWidth === 1", arg=img.element_handle(), timeout=T)
        check("an attached image shows up for the other person", True)
        link = msg.locator(".files a.file")
        expect(link).to_contain_text("회의록 1.txt", timeout=T)
        with b.expect_download(timeout=T) as dl:
            link.click()
        path = dl.value.path()
        check("the other file downloads with its name and bytes",
              dl.value.suggested_filename == "회의록 1.txt" and open(path, "rb").read() == "회의록 내용".encode())
        expect(a.locator("#composer .chip")).to_have_count(0, timeout=T)

        # a video plays in place: record a short WebM from a canvas, send it,
        # and the other side's <video> loads its frames from the server
        webm = bytes(a.evaluate("""async () => {
          const c = document.createElement("canvas"); c.width = 64; c.height = 48;
          const g = c.getContext("2d");
          const rec = new MediaRecorder(c.captureStream(15), { mimeType: "video/webm" });
          const parts = []; rec.ondataavailable = (e) => parts.push(e.data);
          const done = new Promise((r) => { rec.onstop = r; });
          rec.start();
          for (let i = 0; i < 12; i++) {
            g.fillStyle = `hsl(${i * 30},80%,50%)`; g.fillRect(0, 0, 64, 48);
            await new Promise((r) => setTimeout(r, 70));
          }
          rec.stop(); await done;
          return [...new Uint8Array(await new Blob(parts).arrayBuffer())];
        }"""))
        a.set_input_files("#composer input[type=file]", files=[
            {"name": "화면.webm", "mimeType": "video/webm", "buffer": webm},
        ])
        expect(a.locator("#composer .chip")).to_have_count(1, timeout=T)
        a.fill("#compose", "영상 보냅니다")
        a.press("#compose", "Enter")
        vmsg = b.locator("#messages li", has=b.locator(".body", has_text="영상 보냅니다"))
        expect(vmsg.locator(".files video")).to_be_visible(timeout=T)
        expect(vmsg.locator(".files a.file")).to_contain_text("화면.webm", timeout=T)
        poll(b, """(() => { const v = [...document.querySelectorAll('#messages .files video')].pop();
                  return v && v.readyState >= 1 && v.videoWidth === 64 && !v.error; })()""")
        check("an attached video loads in place for the other person", True)
        expect(a.locator("#composer .chip")).to_have_count(0, timeout=T)

        # a large picture is shown as a small preview made in the sender's page;
        # the link still opens the full picture
        big = bytes(a.evaluate("""async () => {
          const c = document.createElement('canvas'); c.width = 2000; c.height = 1500;
          const g = c.getContext('2d');
          for (let i = 0; i < 40; i++) { g.fillStyle = `hsl(${i * 9},70%,50%)`; g.fillRect(i * 50, 0, 50, 1500); }
          const b = await new Promise((r) => c.toBlob(r, 'image/png'));
          return [...new Uint8Array(await b.arrayBuffer())];
        }"""))
        a.set_input_files("#composer input[type=file]", files=[
            {"name": "큰 사진.png", "mimeType": "image/png", "buffer": big},
        ])
        expect(a.locator("#composer .chip")).to_have_count(1, timeout=T)
        a.fill("#compose", "사진 보냅니다")
        a.press("#compose", "Enter")
        pmsg = b.locator("#messages li", has=b.locator(".body", has_text="사진 보냅니다"))
        pimg = pmsg.locator(".files a.image img")
        expect(pimg).to_have_attribute("src", re.compile(r"^/api/thumbs/\d+$"), timeout=T)
        expect(pimg).to_have_attribute("width", "320", timeout=T)
        expect(pimg).to_have_attribute("height", "240", timeout=T)
        expect(pmsg.locator(".files a.image")).to_have_attribute("href", re.compile(r"^/api/files/\d+/"), timeout=T)
        poll(b, """(() => { const i = [...document.querySelectorAll('#messages .files a.image img')].pop();
                  return i && i.complete && i.naturalWidth === 640 && i.naturalHeight === 480; })()""")
        check("a large picture arrives as a 640×480 preview linking to the original", True)
        expect(a.locator("#composer .chip")).to_have_count(0, timeout=T)

        # a voice clip plays in place too: record WebM audio from an oscillator
        clip = bytes(a.evaluate("""async () => {
          const ctx = new AudioContext(); const osc = ctx.createOscillator();
          const dst = ctx.createMediaStreamDestination(); osc.connect(dst); osc.start();
          const rec = new MediaRecorder(dst.stream, { mimeType: "audio/webm" });
          const parts = []; rec.ondataavailable = (e) => parts.push(e.data);
          const done = new Promise((r) => { rec.onstop = r; });
          rec.start(); await new Promise((r) => setTimeout(r, 600));
          rec.stop(); await done; osc.stop(); await ctx.close();
          return [...new Uint8Array(await new Blob(parts).arrayBuffer())];
        }"""))
        a.set_input_files("#composer input[type=file]", files=[
            {"name": "음성 메모.webm", "mimeType": "audio/webm", "buffer": clip},
        ])
        expect(a.locator("#composer .chip")).to_have_count(1, timeout=T)
        a.fill("#compose", "음성 보냅니다")
        a.press("#compose", "Enter")
        amsg = b.locator("#messages li", has=b.locator(".body", has_text="음성 보냅니다"))
        expect(amsg.locator(".files audio")).to_have_count(1, timeout=T)
        expect(amsg.locator(".files a.file")).to_contain_text("음성 메모.webm", timeout=T)
        poll(b, """(() => { const x = [...document.querySelectorAll('#messages .files audio')].pop();
                  return x && x.readyState >= 1 && !x.error; })()""")
        check("an attached voice clip loads in place for the other person", True)
        expect(a.locator("#composer .chip")).to_have_count(0, timeout=T)

        # a voice message recorded with the 🎤 button (fake microphone):
        # discarding attaches nothing; stopping attaches one clip to send
        mic = a.locator("#composer button.mic")
        mic.click()
        expect(mic).to_have_attribute("aria-pressed", "true", timeout=T)
        a.wait_for_timeout(700)
        a.click("#composer button.mic-cancel")
        expect(mic).to_have_attribute("aria-pressed", "false", timeout=T)
        a.wait_for_timeout(300)
        check("a discarded recording attaches nothing", a.locator("#composer .chip").count() == 0)
        mic.click()
        expect(mic).to_have_attribute("aria-pressed", "true", timeout=T)
        expect(mic).to_contain_text("0:01", timeout=T)
        mic.click()
        expect(a.locator("#composer .chip")).to_have_count(1, timeout=T)
        expect(a.locator("#composer .chip")).to_contain_text("Voice ", timeout=T)
        a.fill("#compose", "녹음 보냅니다")
        a.press("#compose", "Enter")
        rmsg = b.locator("#messages li", has=b.locator(".body", has_text="녹음 보냅니다"))
        expect(rmsg.locator(".files audio")).to_have_count(1, timeout=T)
        expect(rmsg.locator(".files a.file")).to_contain_text(".webm", timeout=T)
        poll(b, """(() => { const x = [...document.querySelectorAll('#messages .files audio')].pop();
                  return x && x.readyState >= 1 && x.duration > 0.5 && !x.error; })()""")
        check("a voice message recorded in the page plays for the other person", True)
        expect(a.locator("#composer .chip")).to_have_count(0, timeout=T)

        # the built-in STUN server answers a real Binding request
        import socket, struct
        sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        sock.settimeout(2)
        txid = os.urandom(12)
        sock.sendto(struct.pack("!HHI", 1, 0, 0x2112A442) + txid, ("127.0.0.1", STUN_PORT))
        resp, _ = sock.recvfrom(100)
        port = struct.unpack("!H", resp[26:28])[0] ^ 0x2112
        ip = bytes(x ^ y for x, y in zip(resp[28:32], struct.pack("!I", 0x2112A442)))
        check("STUN tells the client its address", resp[:2] == b"\x01\x01" and resp[8:20] == txid
              and port == sock.getsockname()[1] and ip == bytes([127, 0, 0, 1]))

        # direct file: not stored on the server, sent browser to browser
        def stored():
            return sum(len(fs) for d, _, fs in os.walk(os.path.join(work, "files"))
                       if os.path.basename(d) != "tmp")
        stored_before = stored()
        big = os.urandom(3 * 1024 * 1024 + 123)
        a.set_input_files("#composer input[type=file]", files=[
            {"name": "직접.bin", "mimeType": "application/octet-stream", "buffer": big}])
        a.check("#composer input.direct")
        a.fill("#compose", "직접 보냅니다")
        a.press("#compose", "Enter")
        mine = a.locator("#messages li", has=a.locator(".body", has_text="직접 보냅니다"))
        expect(mine.locator(".file.direct .status")).to_contain_text("Kept in this tab", timeout=T)
        check("nothing was stored on the server", stored() == stored_before)
        theirs = b.locator("#messages li", has=b.locator(".body", has_text="직접 보냅니다"))
        expect(theirs.locator("button.get")).to_be_visible(timeout=T)
        with b.expect_download(timeout=30000) as dl:
            theirs.locator("button.get").click()
        got = open(dl.value.path(), "rb").read()
        check("a direct file arrives whole, browser to browser",
              dl.value.suggested_filename == "직접.bin" and got == big)
        expect(theirs.locator(".file.direct .status")).to_have_text("Received.", timeout=T)
        # The file lived only in ana's tab; after a reload it is gone.
        a.reload()
        expect(a.locator("#me")).to_have_text("Ana Kim", timeout=T)
        a.wait_for_timeout(1500)  # stream connected again
        theirs.locator("button.get").click()
        expect(theirs.locator(".file.direct .status")).to_contain_text("no longer has this file open", timeout=20000)
        check("once the sender's tab is gone, the receiver is told so", True)

        # website inquiry: a guide on another site; the inquiry is mailed
        import http.server, threading
        site_dir = os.path.join(work, "site")
        os.makedirs(site_dir, exist_ok=True)
        with open(os.path.join(site_dir, "index.html"), "w") as fh:
            fh.write(f'<!doctype html><meta charset="utf-8"><h1>회사 홈페이지</h1>'
                     f'<script src="{BASE}/embed.js" async data-label="문의하기"></script>')
        handler = lambda *a, **k: http.server.SimpleHTTPRequestHandler(*a, directory=site_dir, **k)
        site = http.server.ThreadingHTTPServer(("127.0.0.1", SITE_PORT), handler)
        threading.Thread(target=site.serve_forever, daemon=True).start()
        v = browser.new_context().new_page()
        v.on("pageerror", lambda e: errors.append(str(e)))
        v.goto(SITE + "/")
        v.click("#tebektalk-widget-button")
        w = v.frame_locator("#tebektalk-widget-frame")
        expect(w.locator("#messages li.note")).to_contain_text("자동 응답", timeout=T)
        w.locator("#choices button", has_text="가격").click()
        expect(w.locator("#messages li", has_text="AGPL")).to_be_visible(timeout=T)
        check("the guide answers from its fixed texts", True)

        def tell(text):
            w.locator("#compose").fill(text)
            w.locator("#compose").press("Enter")
        tell("견적 문의하고 싶어요")
        expect(w.locator("#messages li", has_text="회사(기관) 이름")).to_be_visible(timeout=T)
        tell("테스트 회사")
        tell("김담당")
        tell("연락 주세요")
        expect(w.locator("#messages li", has_text="형식으로 적어 주세요")).to_be_visible(timeout=T)
        tell("kim@test.example.com")
        expect(w.locator("#choices button", has_text="없음")).to_be_visible(timeout=T)
        w.locator("#choices button", has_text="없음").click()
        tell("내부망에서 쓰려고 합니다.\n견적 부탁드립니다.")
        expect(w.locator("#messages li", has_text="이 내용으로 보낼까요?")).to_contain_text("담당자: 김담당", timeout=T)
        w.locator("#choices button", has_text="보내기").click()
        expect(w.locator("#messages li", has_text="접수되었습니다")).to_be_visible(timeout=T)
        check("a visitor fills the inquiry step by step and sends it", True)
        for _ in range(100):
            if MAILS:
                break
            time.sleep(0.1)
        mail = MAILS[0] if MAILS else ""
        head, _, b64 = mail.partition("\r\n\r\n")
        body = base64.b64decode("".join(b64.split())).decode() if b64 else ""
        check("the inquiry arrives by mail with every answer",
              "Reply-To: <kim@test.example.com>" in head and "회사·기관명: 테스트 회사" in body
              and "연락처: kim@test.example.com" in body and "견적 부탁드립니다." in body
              and "예상 인원" not in body)
        site.shutdown()

        # a video call in the direct message (fake camera and microphone)
        dm_id = a.evaluate("[...S.channels.values()].find(c => c.kind === 'dm' && c.member && c.members.length === 2).id")
        a.evaluate(f"openChannel({dm_id})")
        expect(a.locator("#call-video")).to_be_visible(timeout=T)
        a.click("#call-video")
        expect(a.locator("#call")).to_be_visible(timeout=T)
        expect(b.locator("#call-incoming")).to_be_visible(timeout=T)
        check("the other side is rung", "Ana Kim" in b.locator("#call-incoming-text").inner_text())
        b.click("#call-accept")
        connected = "Call.state().peers.length === 1 && Call.state().peers[0] === 'connected'"
        poll(a, connected)
        poll(b, connected)
        playing = "[...document.querySelectorAll('#call-tiles video')].some(v => v.videoWidth > 0)"
        poll(a, playing)
        poll(b, playing)
        check("a video call connects both ways", True)
        # Avatar mode: ana's camera stops going out; ben sees a drawn face
        # whose mouth moves with ana's (fake, beeping) microphone.
        ana_id = a.evaluate("S.me.id")
        poll(a, "Avatar.state().videoSending === 1")
        a.click("#call-avatar")
        poll(a, "Avatar.state().videoSending === 0")
        seen = f"(r => r && r.on && r.max > 0.05)(Avatar.state().remote[{ana_id}])"
        poll(b, seen)
        tile = f'#call-tiles [data-user="{ana_id}"]'
        check("avatar mode: no camera sent, the avatar moves for the other side",
              b.locator(f"{tile} canvas.avatar").is_visible() and b.locator(f"{tile} video").is_hidden()
              and a.locator("#call-self-avatar").is_visible())
        if AVATAR_KIT:
            # The tracker runs on the camera here (the fake camera shows no
            # face, so the voice still moves the mouth), under the page's CSP.
            csp = urllib.request.urlopen(BASE + "/").headers["content-security-policy"]
            poll(a, "Avatar.state().tracker === 'ready' && Avatar.state().frames > 3", 60000)
            check("face tracking loads from the server's kit and reads camera frames",
                  "'wasm-unsafe-eval'" in csp)
        else:
            check("without the kit, no face tracking (voice only) and no WebAssembly allowed",
                  a.evaluate("Avatar.state().tracker") == "none"
                  and "wasm" not in urllib.request.urlopen(BASE + "/").headers["content-security-policy"])
        # A tracked face (as the landmarker would report it): head tilted,
        # the person's left eye shut, smiling. Ben's side follows.
        a.evaluate("""() => {
          const p = Array.from({ length: 478 }, () => ({ x: 0.5, y: 0.5, z: 0 }));
          const at = (i, x, y) => { p[i] = { x, y, z: 0 }; };
          at(33, 0.4, 0.4); at(263, 0.6, 0.5); at(234, 0.3, 0.5); at(454, 0.7, 0.5);
          at(10, 0.5, 0.2); at(152, 0.5, 0.8); at(1, 0.5, 0.56);
          const shapes = { eyeBlinkLeft: 0.95, mouthSmileLeft: 0.7, mouthSmileRight: 0.7 };
          Avatar.feed({ faceLandmarks: [p], faceBlendshapes: [{ categories:
            Object.entries(shapes).map(([categoryName, score]) => ({ categoryName, score })) }] }, 640, 480);
        }""")
        followed = (f"(f => f && f.t && Math.abs(f.r - Math.atan2(48, 128)) < 0.05 && f.br > 0.9 && f.bl < 0.1"
                    f" && f.s > 0.6)((Avatar.state().remote[{ana_id}] || {{}}).face)")
        poll(b, followed)
        check("a tracked face reaches the other side: tilt, blink, smile", True)
        # Ana picks a look and a colour: ben's side draws it, and ana's
        # browser keeps the choice for the next call.
        a.select_option("#call-avatar-look", label="Cat")
        a.select_option("#call-avatar-colour", label="Blue")
        poll(b, f"(f => f && f.k === 1 && f.h === 210)((Avatar.state().remote[{ana_id}] || {{}}).face)")
        check("a chosen avatar look reaches the other side and is kept",
              a.evaluate("JSON.parse(localStorage.getItem('tebektalk.avatar'))") == {"k": 1, "h": 210})
        a.evaluate("Avatar.feed(null)")
        a.click("#call-avatar")
        poll(a, "Avatar.state().videoSending === 1")
        poll(b, f"!Avatar.state().remote[{ana_id}].on")
        check("leaving avatar mode brings the camera back",
              b.locator(f"{tile} video").is_visible() and b.locator(f"{tile} canvas.avatar").is_hidden())
        # Captions: what ana's device recognises shows under her tile for ben.
        # (Headless Chromium has no on-device recogniser, so it is fed.)
        poll(a, "Captions.state().open === 1")
        a.evaluate("Captions.feed('안녕하세요 벤', false)")
        poll(b, f"(t => t && t.textContent === '안녕하세요 벤')(document.querySelector('{tile} .caption'))")
        a.evaluate("Captions.feed('안녕하세요 벤 반가워요', true)")
        poll(b, f"document.querySelector('{tile} .caption').textContent === '안녕하세요 벤 반가워요'")
        check("captions reach the other side, and show to oneself",
              b.locator(f"{tile} .caption").is_visible()
              and a.locator("#call-self-caption").inner_text() == "안녕하세요 벤 반가워요")
        a.click("#call-mute")
        a.evaluate("Captions.feed('들리면 안 됨', true)")
        b.wait_for_timeout(500)
        a.click("#call-mute")
        check("no captions go out while muted",
              b.locator(f"{tile} .caption").inner_text() == "안녕하세요 벤 반가워요")
        # Without on-device recognition the button explains and does not
        # start listening (no voice goes to a speech service).
        # Headless Chromium's own recogniser crashes the page when asked, so
        # stand in one that cannot process locally (as older browsers).
        a.evaluate("() => { window.SpeechRecognition = window.webkitSpeechRecognition ="
                   " function () { throw new Error('must not be made'); }; }")
        a.click("#call-captions")
        poll(a, "document.querySelector('#call-status').textContent.includes('on-device')")
        check("captions are not started without on-device recognition",
              a.evaluate("Captions.state().on") is False)
        a.click("#call-hangup")
        expect(b.locator("#call")).to_be_hidden(timeout=T)
        check("hanging up ends the call for both", a.locator("#call").is_hidden())
        # Declining: the caller's call ends.
        a.click("#call-audio")
        expect(b.locator("#call-incoming")).to_be_visible(timeout=T)
        b.click("#call-decline")
        expect(a.locator("#call")).to_be_hidden(timeout=T)
        check("declining ends a one-to-one call", b.locator("#call-incoming").is_hidden())

        # secret chats: end-to-end encrypted between ana's and ben's browsers
        ready = "window.Secret && !document.querySelector('#new-secret').hidden"
        # Ben signed in from three browsers; a chat goes to the device he
        # used last, so make it this one.
        b.wait_for_timeout(1100)
        b.reload()
        expect(b.locator("#me")).to_have_text("Ben Lee", timeout=T)
        a.wait_for_function(ready, timeout=T)
        b.wait_for_function(ready, timeout=T)
        a.select_option("#new-secret-user", label="Ben Lee")
        dialogs = []
        on_dialog = lambda d: (dialogs.append(d.message), d.dismiss())
        a.on("dialog", on_dialog)
        a.click("#new-secret button[type=submit]")
        try:
            expect(a.locator("#secret-title")).to_have_text("🔐 Ben Lee", timeout=T)
        except AssertionError:
            annotate("secret start: note=" + a.locator("#secret-note").inner_text()
                     + " dialogs=" + repr(dialogs)
                     + " devices=" + a.evaluate("fetch('/api/secret/users/' + [...S.users.values()].find(u => u.name === 'ben').id + '/devices').then(r => r.text())"))
            raise
        a.remove_listener("dialog", on_dialog)
        check("a secret chat starts", a.locator("#secret").is_visible() and a.locator("#channel").is_hidden())
        b.locator("#secrets a", has_text="Ana Kim").click()
        expect(b.locator("#secret-title")).to_have_text("🔐 Ana Kim", timeout=T)
        b.fill("#secret-compose", "비밀 첫 인사입니다")
        b.press("#secret-compose", "Enter")
        expect(a.locator("#secret-messages li", has_text="비밀 첫 인사입니다")).to_be_visible(timeout=T)
        check("the invited side can write first", True)
        a.fill("#secret-compose", "아무도 모르는 비밀 답장 qz81")
        a.press("#secret-compose", "Enter")
        expect(b.locator("#secret-messages li", has_text="비밀 답장 qz81")).to_be_visible(timeout=T)
        check("secret messages arrive and decrypt", True)
        raw = b"".join(open(os.path.join(work, f), "rb").read()
                       for f in os.listdir(work) if f.startswith("tebektalk.db"))
        check("the server's files never hold the text", "비밀 답장 qz81".encode() not in raw
              and "Ana Kim".encode() in raw)
        a.click("#secret-safety")
        b.click("#secret-safety")
        num = lambda p: p.locator("#secret-safety-text").inner_text().split(".")[0]
        expect(a.locator("#secret-safety-text")).to_contain_text("Safety number:", timeout=T)
        expect(b.locator("#secret-safety-text")).to_contain_text("Safety number:", timeout=T)
        check("both see the same safety number", num(a) == num(b) and len(num(a)) > 60)
        b.fill("#secret-search", "답장")
        expect(b.locator("#secret-messages li")).to_have_count(1, timeout=T)
        check("search in a secret chat works on the device", True)
        b.fill("#secret-search", "")
        b.reload()
        expect(b.locator("#me")).to_have_text("Ben Lee", timeout=T)
        b.locator("#secrets a", has_text="Ana Kim").click()
        expect(b.locator("#secret-messages li")).to_have_count(2, timeout=T)
        check("the chat is kept in the browser across a reload", True)
        b.fill("#secret-compose", "새로고침 뒤에도 보냅니다")
        b.press("#secret-compose", "Enter")
        expect(a.locator("#secret-messages li", has_text="새로고침 뒤에도")).to_be_visible(timeout=T)
        check("the session survives a reload", True)
        a.once("dialog", lambda d: d.accept())
        a.click("#secret-end")
        expect(b.locator("#secret-ended")).to_be_visible(timeout=T)
        check("ending the chat reaches the other side", b.locator("#secret-composer").is_hidden())
        b.locator("#channels a").first.click()
        expect(b.locator("#channel")).to_be_visible(timeout=T)

        # a notification click opens /?c=<channel>: that channel is shown
        target = b.evaluate("[...S.channels.values()].find(c => c.member && c.id !== S.current).id")
        b.goto(f"{BASE}/?c={target}")
        b.wait_for_function(f"S.current === {target} && location.search === ''", timeout=T)
        check("opening from a notification shows its channel", True)

        # sign out ends the session for the stream too
        b.click("#logout")
        expect(b.locator("#login")).to_be_visible(timeout=T)
        check("sign out returns to the sign-in form", True)

        # administration: an admin adds a person, changes the role, turns
        # them off; it is all in the audit log; and changes own password
        c = browser.new_context().new_page()
        c.on("pageerror", lambda e: errors.append(str(e)))
        sign_in(c, "boss")
        expect(c.locator("#me")).to_have_text("The Boss", timeout=T)
        check("members see no admin button", a.locator("#admin-open").is_hidden())
        c.click("#admin-open")
        expect(c.locator("#admin-users tr[data-user=ana]")).to_be_visible(timeout=T)
        c.fill("#admin-new-name", "dana")
        c.fill("#admin-new-display", "Dana Choi")
        c.fill("#admin-new-password", "password-456")
        c.click("#admin-new button[type=submit]")
        row = c.locator("#admin-users tr[data-user=dana]")
        expect(row).to_be_visible(timeout=T)
        row.locator("select").select_option("guest")
        expect(c.locator("#admin-audit li").first).to_contain_text("role member → guest", timeout=T)
        c.once("dialog", lambda d: d.accept())
        row.locator("button.toggle").click()
        expect(row).to_have_class("off", timeout=T)
        r = urllib.request.Request(BASE + "/api/login", method="POST",
                                   data=json.dumps({"name": "dana", "password": "password-456"}).encode())
        r.add_header("content-type", "application/json")
        try:
            urllib.request.urlopen(r, timeout=5)
            refused = False
        except urllib.error.HTTPError as e:
            refused = e.code == 401
        check("a person turned off cannot sign in", refused)
        audit = c.locator("#admin-audit").inner_text()
        check("the audit log has every step", "added (member)" in audit and "turned off" in audit
              and "role member → guest" in audit)
        answers = iter(["password-123", "boss-new-password"])
        c.on("dialog", lambda d: d.accept(next(answers, "")))
        c.click("#password-change")
        c.wait_for_timeout(1500)
        r = urllib.request.Request(BASE + "/api/login", method="POST",
                                   data=json.dumps({"name": "boss", "password": "boss-new-password"}).encode())
        r.add_header("content-type", "application/json")
        check("an admin changes their own password", urllib.request.urlopen(r, timeout=5).status == 200)

        unexpected = [e for e in errors if "401" not in e and "400" not in e
                      and "Failed to load resource" not in e and "WebSocket" not in e]
        check("no script errors: " + "; ".join(unexpected[:5]), not unexpected)
        browser.close()
except Exception as e:
    import traceback
    line = [f for f in traceback.extract_tb(e.__traceback__) if f.filename.endswith("browser-test.py")]
    where = f"line {line[-1].lineno}: {line[-1].line}" if line else "?"
    head = "\n".join(str(e).splitlines()[:8])
    annotate(f"after {len(results)} checks ({sum(results)} ok), {where}\n{type(e).__name__}: {head}")
    if "errors" in globals() and errors:
        annotate("page errors: " + " | ".join(errors[-10:]))
    raise
finally:
    server.terminate()

print(f"{sum(results)}/{len(results)} passed")
sys.exit(0 if all(results) else 1)
