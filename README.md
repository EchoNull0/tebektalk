# Tebektalk

A self-hosted team chat server: one binary, one SQLite file, no user or
message limits, single sign-on included.

> **Status: early development (stage 4 of 8).** Accounts, channels, direct
> messages, threads, reactions, editing and deleting, mentions, unread counts
> kept on the server, search that works for Korean, file attachments,
> company-account sign-in (OpenID Connect), a resumable event stream and a
> web client. Not yet: notifications, S3 storage for files.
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
        [--stun 0.0.0.0:3478] [--ice-servers '[{"urls":"turn:…","username":"…","credential":"…"}]']

Then open http://127.0.0.1:8080/ and sign in. Put it behind a TLS reverse
proxy for anything but a local test.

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
- `GET /api/search?q=…` (`channel`, `before`, `limit` optional): messages
  containing every word of the query, newest first, from channels you may
  read. Any part of a word of two or more characters is found, so `서버`
  finds `서버가` and `서버에서`; case and accents are ignored, punctuation is
  not searched.
- Files: `POST /api/files?channel=ID` with the raw file as the body and its
  URL-encoded name in `X-File-Name`; then post a message with `file_ids`.
  Unattached uploads are removed after a day; deleting a message removes its
  files from disk. `GET /api/files/ID/NAME` serves them to those who may read
  the message; only PNG, JPEG, GIF and WebP are shown inline, everything
  else is a download. Files live under `DATA/files`.
- Direct files: `POST /api/files/offer` (`channel_id`, `name`, `size`,
  `type`) records the file without its bytes; post it with `file_ids` as
  usual. A receiver and the sender exchange WebRTC session descriptions with
  `POST /api/files/ID/signal` (`to`, `data`); the server hands them to the
  other person's open event streams as `{"type":"signal"}` frames and keeps
  nothing. A reader may signal only the sender; the sender only readers.
  `--stun ADDR` runs a small built-in STUN server so browsers can find their
  public address. Browsers behind strict NATs (some mobile networks) need a
  TURN relay, given with `--ice-servers`; without one, a direct transfer
  between them fails and says so.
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
