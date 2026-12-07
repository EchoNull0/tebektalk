#!/usr/bin/env python3
"""Makes a database with an old release, for tests/upgrade.rs: the result is
committed as tests/fixtures/db-vN.sqlite and every later version must open
it and keep all of it.

usage: make-old-db.py PATH-TO-OLD-TEBEKTALK OUT-FILE
Uses whatever the old version offers (threads, reactions, search, files…).
"""
import json, os, shutil, subprocess, sys, tempfile, time, urllib.request, urllib.error

binary, out = sys.argv[1], sys.argv[2]
work = tempfile.mkdtemp()
PORT = 18871
BASE = f"http://127.0.0.1:{PORT}"


def run(*args, stdin=None):
    r = subprocess.run([binary, *args, "--data", work], input=stdin, text=True, capture_output=True)
    assert r.returncode == 0, (args, r.stderr)


run("user", "add", "ana", "--role", "admin", "--display-name", "Ana Kim", stdin="password-123\n")
run("user", "add", "ben", "--display-name", "Ben Lee", stdin="password-123\n")
srv = subprocess.Popen([binary, "serve", "--data", work, "--listen", f"127.0.0.1:{PORT}", "--no-push"],
                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)


def call(method, path, body=None, token=None, raw=None, headers=None):
    data = raw if raw is not None else (json.dumps(body).encode() if body is not None else None)
    req = urllib.request.Request(BASE + path, method=method, data=data)
    req.add_header("content-type", "application/json")
    for k, v in (headers or {}).items():
        req.add_header(k, v)
    if token:
        req.add_header("authorization", "Bearer " + token)
    try:
        with urllib.request.urlopen(req, timeout=5) as r:
            return r.status, json.loads(r.read() or b"{}")
    except urllib.error.HTTPError as e:
        return e.code, {}


try:
    for _ in range(100):
        try:
            urllib.request.urlopen(BASE + "/", timeout=1)
            break
        except OSError:
            time.sleep(0.05)
    ta = call("POST", "/api/login", {"name": "ana", "password": "password-123"})[1]["token"]
    tb = call("POST", "/api/login", {"name": "ben", "password": "password-123"})[1]["token"]
    general = call("POST", "/api/channels", {"name": "general"}, ta)[1]["id"]
    call("POST", f"/api/channels/{general}/join", {}, tb)
    secret = call("POST", "/api/channels", {"name": "plans", "private": True}, ta)[1]["id"]
    dm = call("POST", "/api/dms", {"user_ids": [2]}, ta)[1]["id"]
    first = call("POST", "/api/messages", {"channel_id": general, "body": "회의록 공유합니다 @ben", "nonce": "n1"}, ta)[1]
    call("POST", "/api/messages", {"channel_id": general, "body": "확인했어요"}, tb)
    call("POST", "/api/messages", {"channel_id": secret, "body": "비공개 계획"}, ta)
    call("POST", "/api/messages", {"channel_id": dm, "body": "둘만의 대화"}, ta)
    # Later features, where the old version has them.
    call("POST", "/api/messages", {"channel_id": general, "body": "스레드 답글", "thread_root": first["id"]}, tb)
    call("POST", f"/api/messages/{first['id']}/reactions", {"emoji": "👍", "add": True}, tb)
    st, edited = call("POST", "/api/messages", {"channel_id": general, "body": "고치기 전"}, ta)
    call("POST", f"/api/messages/{edited['id']}/edit", {"body": "고친 뒤"}, ta)
    call("POST", f"/api/channels/{general}/read", {"message_id": first["id"]}, tb)
    call("POST", f"/api/files?channel={general}", raw=b"hello file", token=ta,
         headers={"x-file-name": "note.txt", "content-type": "application/octet-stream"})
finally:
    srv.terminate()
    srv.wait()
# One file, WAL folded in.
subprocess.run(["sqlite3", os.path.join(work, "tebektalk.db"), "PRAGMA wal_checkpoint(TRUNCATE); VACUUM;"], check=True)
shutil.copy(os.path.join(work, "tebektalk.db"), out)
shutil.rmtree(work)
print("wrote", out)
