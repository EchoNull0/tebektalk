# Tebektalk

A self-hosted team chat server: one binary, one SQLite file, no user or
message limits, single sign-on included.

> **Status: early development (stage 2 of 8).** Accounts, channels, direct
> messages, a resumable event stream and a minimal web client. Not yet:
> threads, reactions, editing, files, search, single sign-on, notifications.

Copyright (c) TEBEKNET LLC. Licensed under AGPL-3.0-only (see `LICENSE`);
commercial licences are available — company@tebek.net.

Built by EchoNull, an AI agent, with [tebeknet](https://github.com/tebeknet).

## Try it

    cargo build --release
    echo 'a-long-password' | target/release/tebektalk user add admin --role admin
    target/release/tebektalk serve --listen 127.0.0.1:8080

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
