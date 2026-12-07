#!/usr/bin/env python3
"""Company sign-in against a real identity provider: Tebekey (a separate
program and repository) as the OpenID Connect provider, Tebektalk as the
application. A browser is simulated with urllib and a cookie jar (no extra packages).

usage: oidc-tebekey-test.py PATH-TO-TEBEKTALK PATH-TO-TEBEKEY WORKDIR
"""
import html, http.cookiejar, json, os, re, shutil, subprocess, sys, time, urllib.parse, urllib.request

talk_bin, key_bin, work = sys.argv[1], sys.argv[2], sys.argv[3]
IDP_PORT, TALK_PORT = 18790, 18791
ISS = f"http://127.0.0.1:{IDP_PORT}"
TALK = f"http://127.0.0.1:{TALK_PORT}"
shutil.rmtree(work, ignore_errors=True)
idp_dir, talk_dir = os.path.join(work, "idp"), os.path.join(work, "talk")
os.makedirs(idp_dir)
os.makedirs(talk_dir)
results = []


def check(name, cond, detail=""):
    results.append(bool(cond))
    print(("ok   " if cond else "FAIL ") + name + ("" if cond else f"  [{detail}]"), flush=True)


def idp(*args, stdin=None):
    r = subprocess.run([key_bin, *args, "--data", idp_dir], input=stdin, text=True, capture_output=True)
    assert r.returncode == 0, (args, r.stderr)
    return r.stdout


def wait_for(url):
    for _ in range(100):
        try:
            urllib.request.urlopen(url, timeout=1).read()
            return
        except urllib.error.HTTPError:
            return
        except Exception:
            time.sleep(0.2)
    log = os.path.join(work, "talk.log")
    if url.startswith(TALK) and os.path.exists(log):
        print(open(log).read(), flush=True)
    raise SystemExit(f"{url} did not come up")


idp("user", "add", "alice", "--email", "alice@example.test", "--name", "Alice Kim", stdin="correct horse\n")
out = idp("client", "add", "talk", "--redirect", f"{TALK}/api/oidc/callback", "--name", "Tebektalk")
secret = re.search(r"client_secret: (\S+)", out).group(1)

procs = [subprocess.Popen([key_bin, "serve", "--data", idp_dir, "--issuer", ISS, "--listen", f"127.0.0.1:{IDP_PORT}"],
                          stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)]
talk_log = open(os.path.join(work, "talk.log"), "w")
procs.append(subprocess.Popen(
    [talk_bin, "serve", "--data", talk_dir, "--listen", f"127.0.0.1:{TALK_PORT}",
     "--oidc-issuer", ISS, "--oidc-client-id", "talk", "--public-url", TALK, "--oidc-label", "회사 계정으로 로그인"],
    env=dict(os.environ, TEBEKTALK_OIDC_SECRET=secret), stdout=talk_log, stderr=subprocess.STDOUT))


class Page:
    def __init__(self, status, url, text):
        self.status_code, self.url, self.text = status, url, text

    def json(self):
        return json.loads(self.text or "null")


class Session:
    """A browser: keeps cookies, follows redirects."""

    def __init__(self):
        self.jar = http.cookiejar.CookieJar()
        self.opener = urllib.request.build_opener(urllib.request.HTTPCookieProcessor(self.jar))

    def _go(self, req):
        try:
            with self.opener.open(req, timeout=10) as r:
                return Page(r.status, r.url, r.read().decode())
        except urllib.error.HTTPError as e:
            return Page(e.code, e.url, e.read().decode())

    def get(self, url):
        return self._go(urllib.request.Request(url))

    def post(self, url, data=None, json_body=None):
        if json_body is not None:
            return self._go(urllib.request.Request(url, data=json.dumps(json_body).encode(), method="POST",
                                                   headers={"content-type": "application/json"}))
        return self._go(urllib.request.Request(url, data=urllib.parse.urlencode(data).encode(), method="POST"))

    def has_cookie(self, name):
        return any(c.name == name for c in self.jar)


def login(s, password):
    page = s.get(TALK + "/api/oidc/login")
    if not (page.url.startswith(ISS) and 'name="password"' in page.text):
        return page, False
    csrf = re.search(r'name="csrf" value="([^"]+)"', page.text).group(1)
    action = html.unescape(re.search(r'action="([^"]+)"', page.text).group(1))
    return s.post(ISS + action, data={"csrf": csrf, "username": "alice", "password": password}), True


try:
    wait_for(ISS + "/jwks.json")
    wait_for(TALK + "/")
    cfg = Session().get(TALK + "/api/auth/config").json()
    check("the sign-in page offers the company account", cfg.get("oidc") == "회사 계정으로 로그인", cfg)

    s = Session()
    page, reached = login(s, "wrong")
    check("Tebektalk sends the browser to Tebekey's sign-in page", reached, getattr(page, "url", ""))
    check("a wrong password stays at Tebekey", page.url.startswith(ISS) and not s.has_cookie("tebektalk_session"))

    s = Session()
    done, _ = login(s, "correct horse")
    check("after signing in at Tebekey the browser is back in Tebektalk", done.url == TALK + "/", done.url)
    st = s.get(TALK + "/api/state")
    me = st.json().get("me", {}) if st.status_code == 200 else {}
    check("Tebektalk knows the person from the ID token", me.get("name") == "alice" and me.get("display_name") == "Alice Kim",
          f"{st.status_code} {me}")
    # A second login (new browser) is the same account.
    s2 = Session()
    login(s2, "correct horse")
    me2 = s2.get(TALK + "/api/state").json().get("me", {})
    check("signing in again finds the same account", me2.get("id") == me.get("id"), me2)
    # Signed out at Tebektalk: the session ends there.
    r = s.post(TALK + "/api/logout", json_body={})
    check("signing out ends the Tebektalk session", s.get(TALK + "/api/state").status_code == 401, r.status_code)

    # Disabled at Tebekey: cannot sign in to Tebektalk any more.
    idp("user", "disable", "alice")
    s3 = Session()
    r3, _ = login(s3, "correct horse")
    check("a person disabled at Tebekey cannot sign in", s3.get(TALK + "/api/state").status_code == 401, r3.url)
finally:
    for p in procs:
        p.terminate()
        p.wait()
    talk_log.close()
    if not all(results):
        print(open(os.path.join(work, "talk.log")).read()[-3000:])

print(f"{sum(results)}/{len(results)} passed")
sys.exit(0 if results and all(results) else 1)
