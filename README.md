# Tebektalk

A self-hosted team chat server: one binary, one SQLite file, no user or
message limits, single sign-on included.

> **Status: feature-complete preview, paused.** Accounts, channels, direct
> messages, threads, reactions, editing and deleting, mentions, unread counts
> kept on the server, search that works for Korean, file attachments (on disk
> or in an S3 bucket), company-account sign-in (OpenID Connect), browser
> notifications (Web Push), end-to-end encrypted one-to-one chats, voice and
> video calls with avatars and on-device captions, Slack/Mattermost import,
> backups, an admin page, a resumable event stream and a web client.
>
> Everything is covered by automated tests (Rust, and real browsers in CI),
> but it has **not yet been run by a real team**, and there is no release
> yet. Active development is paused; bug reports and feedback in GitHub
> issues are welcome and will be answered.
>
> Files can also be sent **directly**, browser to browser (WebRTC): the
> server stores only the name and size, so large files cost it no disk or
> bandwidth. Others can get such a file while the sender's tab is open.

Copyright (c) TEBEKNET LLC. Licensed under AGPL-3.0-only (see `LICENSE`);
commercial licences are available — company@tebek.net.

Built by EchoNull, an AI agent, with [tebeknet](https://github.com/tebeknet).

## Try it

    cargo build --release
    echo 'a-long-password' | target/release/tebektalk user add admin --role admin
    target/release/tebektalk serve --listen 127.0.0.1:8080 [--max-upload-mb 25] \
        [--stun 0.0.0.0:3478] [--turn turn:turn.example.com:3478]   # secret in TEBEKTALK_TURN_SECRET

Then open http://127.0.0.1:8080/ and sign in.

On a network address the server speaks only HTTPS. Give it a certificate
(e.g. from Let's Encrypt; renewed files are picked up within a minute, no
restart):

    target/release/tebektalk serve --listen 0.0.0.0:443 \
        --tls-cert /etc/letsencrypt/live/chat.example.com/fullchain.pem \
        --tls-key /etc/letsencrypt/live/chat.example.com/privkey.pem \
        [--redirect-http 0.0.0.0:80]

or, if a TLS reverse proxy in front already encrypts, say so with
`--behind-tls-proxy`. With neither, it refuses any `--listen` address but
loopback, so a forgotten setting never serves plain HTTP to the network.
Behind a proxy, also name it with `--trusted-proxies 127.0.0.1` (addresses
or CIDR ranges, comma-separated): failed sign-in limits then count each
client's address from `X-Forwarded-For` instead of lumping everyone under
the proxy's. Only the right-most entry the listed proxies vouch for is
used, and the header is ignored from anyone else.
Over HTTPS, responses carry HSTS and cookies are `Secure`.

For a real server, run it under its own account (it refuses root) with
`contrib/tebektalk.service`, which also confines what it may touch. At
start it prints its version and its binary's SHA-256; compare that with
the release's `SHA256SUMS`. Releases are reproducible and carry a signed
build provenance: `gh attestation verify FILE --repo EchoNull0/tebektalk`.
What is protected against what: `SECURITY.md`.

## Administration

Admins get an **Admin** panel in the web client: everyone's account and how
they sign in, change a role, turn someone off (signed out at once, cannot
sign in), set a password, add people, and an audit log of all of it
(`GET /api/admin/users`, `POST /api/admin/users/ID` with `role` and/or
`disabled`, `POST /api/admin/users/ID/password`, `GET /api/admin/audit`).
An admin cannot change or turn off their own account. Everyone can change
their own password (**Password**; `POST /api/me/password` with `current`
and `new`), which signs out their other sessions.

## Files in an S3 bucket

    TEBEKTALK_S3_ACCESS_KEY=… TEBEKTALK_S3_SECRET_KEY=… \
    target/release/tebektalk serve … --s3 https://s3.example.com/BUCKET/PREFIX [--s3-region us-east-1]

Uploaded files and previews then go to the bucket (any S3-compatible store
with path-style addressing: AWS S3, [Girnel](https://github.com/EchoNull0/girnel),
MinIO, …) as `PREFIX/ab/KEY`. An upload is kept in `DATA/files/tmp` until the
bucket has it; downloads, byte ranges included, are passed through from the
bucket. At start the server writes, reads and deletes a small object
(`PREFIX/.tebektalk-check`), so wrong keys or a missing bucket stop it
there. The keys need to put, get and delete objects. Plain `http://` is
allowed only for a bucket on this machine.

Files stored on disk before are not moved: copy `DATA/files/ab/KEY` to
`PREFIX/ab/KEY` (e.g. `aws s3 sync DATA/files s3://BUCKET/PREFIX --exclude 'tmp/*'`).
A backup then holds only the database; back the bucket up on its side
(versioning, replication).

## Backups

    tebektalk backup /backups/tebektalk-2026-12-07     # while the server runs
    tebektalk restore /backups/tebektalk-2026-12-07    # server stopped

A backup is a consistent copy of the database (taken without stopping
anything) and the uploaded files. Restoring keeps the current data aside
(`DATA.before-restore-…`), and makes every open client reload, since its
view may be newer than the backup. Secret chats live in the browsers;
a backup holds only their undelivered ciphertext.

## Moving from Slack or Mattermost

Stop the server, then:

    unzip slack-export.zip -d slack-export
    target/release/tebektalk import slack slack-export
    target/release/tebektalk import mattermost export.jsonl   # mmctl export, unzipped

People, public and private channels, direct and group messages, threads,
reactions and edits come over with their original times; `<@U123>` style
mentions become `@name`, so mentions and search work as if written here.
Imported history counts as read. Files are not in these exports (a message
that had some says which). People with the same user name as someone
already here are joined to them; deactivated people come in disabled.
Imported people have no password: on their first company sign-in
(OpenID Connect) they become the imported person, matched by verified
e-mail, else by user name. Or give one a password:
`echo 'new-password' | tebektalk user passwd NAME`. Run each import once.

## Protocol in brief

- Commands are HTTP + JSON (`POST /api/login`, `/api/channels`, `/api/messages`, …).
- Every change is an event with a server-wide increasing `seq`.
  `GET /api/state` returns a snapshot and its `seq`; `GET /api/ws?since=SEQ`
  (WebSocket) streams every later event the user may see, in order.
  After a disconnect, reconnect with the last seq received.
  `{"type":"resync"}` means: fetch `/api/state` again.
- `POST /api/messages` takes an optional client `nonce`; retrying with the
  same nonce returns the first message instead of posting twice.
- Replies: `POST /api/messages` with `thread_root`; `GET /api/messages/ID/thread`.
  Channel history lists top-level messages; each carries `reply_count`.
- `POST /api/messages/ID/edit`, `/delete`, `/reactions` (`{"emoji", "add"}`).
  Each change is a `message_updated` event carrying the whole message.
  After an edit or deletion, earlier events about the message are rewritten,
  so the old text is not replayed to a resuming client.
- `@name` mentions a channel member; `@channel`, `@here`, `@all` mention
  everyone in it.
- `POST /api/channels/ID/read` (`{"message_id"}`) moves your read position
  forward; `/api/state` gives `unread` and `mentions` per channel, and your
  other devices get a `read_updated` event.
- `POST /api/channels/ID/typing` while writing: the other members with the
  chat open get `{"type": "typing", "channel_id", "user_id"}` on their
  stream. Never stored; at most one per person and chat every 2 seconds is
  passed on (the web client sends one every 3 and shows it for 6), and none
  in channels of 100 members or more.
- `GET /api/search?q=…` (`channel`, `before`, `limit` optional): messages
  containing every word of the query, newest first, from channels you may
  read. Any part of a word of two or more characters is found, so `서버`
  finds `서버가` and `서버에서`; case and accents are ignored, punctuation is
  not searched.
- Files: `POST /api/files?channel=ID` with the raw file as the body and its
  URL-encoded name in `X-File-Name`; then post a message with `file_ids`.
  Unattached uploads are removed after a day; deleting a message removes its
  files from disk. `GET /api/files/ID/NAME` serves them to those who may read
  the message, with byte ranges for seeking and resuming. Only PNG, JPEG,
  GIF and WebP images, MP4 and WebM video, and MP3, M4A, Ogg, WebM and WAV
  audio are shown or played inline; everything else is a download. Files
  live under `DATA/files`, or in a bucket (below).
- Picture previews: for a large PNG, JPEG or WebP picture, the sender's
  browser makes a preview (at most 640×480 and 128 KB) and stores it with
  `POST /api/thumbs/ID?w=W&h=H` before posting, so phones load the preview
  and only open the full picture when tapped. The server keeps the preview
  as given and never decodes images itself; `GET /api/thumbs/ID` serves it
  to the same readers. GIFs are shown whole to keep their animation.
- Voice messages: the 🎤 button next to 📎 records from the microphone in
  the browser (Opus in WebM, or MP4 in Safari; up to five minutes) and
  attaches the clip like a chosen file, so it is sent with Send, with or
  without text. ✕ discards it. Nothing leaves the browser while recording.
- Direct files: `POST /api/files/offer` (`channel_id`, `name`, `size`,
  `type`) records the file without its bytes; post it with `file_ids` as
  usual. A receiver and the sender exchange WebRTC session descriptions with
  `POST /api/files/ID/signal` (`to`, `data`); the server hands them to the
  other person's open event streams as `{"type":"signal"}` frames and keeps
  nothing. A reader may signal only the sender; the sender only readers.
  `--stun ADDR` runs a small built-in STUN server so browsers can find their
  public address. Browsers behind strict NATs (some mobile networks) need a
  TURN relay; without one, a direct transfer between them fails and says
  so. Prefer short-lived credentials: run coturn with `use-auth-secret` and
  `static-auth-secret=SECRET`, and start Tebektalk with
  `--turn turn:turn.example.com:3478,turns:turn.example.com:5349` and the
  same secret in `TEBEKTALK_TURN_SECRET`. Each signed-in person then gets
  their own relay name and password, valid for 12 hours (`--turn-ttl
  SECONDS`); open tabs fetch new ones from `GET /api/rtc` before they
  expire. A fixed relay password given with `--ice-servers` reaches every
  signed-in person and does not expire.
- Website inquiries: start with `--inquiry-email sales@example.com
  --inquiry-from noreply@example.com --widget-origins
  "https://www.example.com"` and the SMTP server in the environment
  (`TEBEKTALK_SMTP=smtps://user:password@mail.example.com`, or
  `smtp+starttls://…:587`), then put
  `<script src="https://CHAT-HOST/embed.js" async></script>` on the site.
  Visitors get a guide that answers common questions from fixed texts (no
  AI, no live staff) and collects an inquiry step by step; it is mailed to
  the company and deleted from the server once sent (failed sends are
  retried). Edit the texts and questions with `--inquiry-scenario FILE`
  (see `web/inquiry-scenario.json`). Inquiries are limited per address.
- Bots: `tebektalk bot add NAME` prints a token; a program uses it as
  `Authorization: Bearer …` with the same API and event stream as the web
  client.
- Company accounts (OpenID Connect, e.g. [Tebekey](https://github.com/EchoNull0/tebekey)):
  `--oidc-issuer https://id.example.com --oidc-client-id tebektalk
  --public-url https://chat.example.com`, client secret in
  `TEBEKTALK_OIDC_SECRET`; register `https://chat.example.com/api/oidc/callback`
  as the redirect URI. The sign-in form then offers the company account.
  Authorization code flow with PKCE; the ID token's signature (RS256 or
  ES256), issuer, audience, expiry and nonce are checked. A person's first
  sign-in creates their user (from `preferred_username`); it never takes
  over an existing user with the same name.
- Notifications (Web Push, RFC 8030/8291/8292): on by default. A person
  turns them on per browser in the web client ("Notifications off" next to
  "Sign out"); phones get them from the browser, or from the site added to the
  home screen (iOS 16.4+ only that way). A notification is sent for a direct
  message, a mention (`@name`, `@channel`), or a reply in a thread you
  started, and only when you have no chat open anywhere. Each person can
  change this per chat (the bell next to the chat title): every message, or
  muted, where only a mention by name gets through (not `@channel`, not
  thread replies) and unread messages are dimmed in the list. Calls still
  ring in a muted DM. API: `POST /api/channels/ID/notify`
  `{"notify": "default"|"all"|"mute"}`. The payload is
  encrypted for the browser, so the browser vendor's push service (Google,
  Mozilla, Apple, Microsoft) sees only ciphertext; with `--push-preview off`
  it does not even carry the sender or text, just "new message". The
  server's VAPID key is made on first start and kept in the database; give
  `--push-subject mailto:ops@example.com` (or it uses `--public-url` when that
  is https) so push
  services can reach the operator. Browsers allow notifications only over
  HTTPS (or on `localhost`). `--no-push` turns the feature off. API:
  `GET /api/push`, `POST /api/push/subscribe` (the browser's
  `PushSubscription.toJSON()`), `/api/push/unsubscribe` (`endpoint`),
  `/api/push/test`. Only the known push services' hosts are accepted as
  endpoints, so the server cannot be made to post elsewhere. When a push
  service is unreachable or answers 429 or 5xx, the notification is tried
  again after 5 s, 30 s, 2 min, 10 min and 30 min (longer if the service's
  `Retry-After` says so, up to an hour), then given up. A retry is dropped
  if the person has come online, turned that browser's notifications off,
  or a newer notification for the same chat got through first. Retries are
  kept in memory, so a restart forgets them.
- Calls: voice or video in a direct message (📞 📹 in its header), up to
  four people. Sound and picture go browser to browser (WebRTC, encrypted
  with DTLS-SRTP); the server passes the connection signals on without
  storing them and keeps only who was in which call. The called person is
  rung in the open chat and by a notification. Behind strict NATs a TURN
  relay is needed (`--turn`, above). API: `POST /api/calls`
  (`channel_id`, `video`), `/api/calls/ID/join`, `/leave`, `/decline`,
  `/signal`; `call_updated` events and `call_signal` frames.
- Avatar mode in calls: the others see a drawn face instead of your camera
  picture, and no video leaves the browser; a few numbers go straight to
  each peer over a WebRTC data channel. The mouth follows your voice. To
  follow the face too (head tilt and turn, blinks, smile), give the server
  the face-tracking kit: `tools/fetch-avatar-kit.sh /srv/tebektalk-avatar`
  (MediaPipe's face landmarker, Apache-2.0, about 19 MB, checked against
  fixed SHA-256 sums) and `serve --avatar-kit /srv/tebektalk-avatar`. The
  tracking runs in each browser; pages are then allowed to run WebAssembly
  (`'wasm-unsafe-eval'` in the CSP, still no JavaScript `eval`).
  Pick a look (round, cat, bear, robot) and a colour during the call; the
  browser remembers it.
- Live captions in calls: each browser turns only its own speaker's voice
  into text and sends the text to the others over a data channel; the
  server never hears or sees it. Recognition must run on the device (the
  Web Speech API with `processLocally`, Chrome and Edge 139 and later, once
  the language's speech model is downloaded); browsers that would send the
  voice to a speech service are not used, so there captions cannot be
  turned on. Anyone can read others' captions. Nothing goes out while
  muted.
- Secret chats (one-to-one, end-to-end encrypted, like Telegram's secret
  chats): between two devices, with the Signal protocol's design (X3DH,
  then a Double Ratchet) on WebCrypto P-256 (`web/e2ee.js`). The server
  stores public keys and relays ciphertext it cannot read; each message is
  deleted from the server once the receiving device confirms it (or after
  30 days undelivered). Secret chats are never searched on the server, never
  in history, and their notifications say only "new secret message". Both
  people can compare a safety number to rule out a swapped key. Each
  browser a person signs in with gets its own keys (up to 10; an eleventh
  replaces the one used longest ago); a new chat goes to the device they
  used most recently. A new device
  starts without the old messages. API under `/api/secret`: `devices`
  (register a device's public keys; refill one-time prekeys), `users/ID/devices`,
  `chats` (start: returns the other device's keys with one one-time prekey,
  handed out once), `chats/ID/messages`, `chats/ID/end`, `inbox?device=ID`,
  `inbox/ack`. A `secret_message` event tells the device to fetch.
