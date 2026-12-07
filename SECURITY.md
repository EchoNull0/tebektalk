# Security

Report a vulnerability privately to company@tebek.net (not in a public
issue). You will get an answer within a few days.

## What protects what

| Threat | Protection |
| --- | --- |
| Someone on the network path (Wi-Fi, ISP, hosting network) | TLS. The server speaks HTTPS itself (`--tls-cert`) or is told a TLS proxy is in front (`--behind-tls-proxy`); otherwise it listens on loopback only. HSTS and `Secure` cookies over HTTPS. |
| A leaked database or backup | Passwords are Argon2id hashes; session and bot tokens are stored hashed. **Secret chats** are end-to-end encrypted: the server holds only public keys and ciphertext, and deletes each message once delivered. Channels and ordinary direct messages are stored readable, so the server can search them and an administrator can keep them. |
| An operator reading secret chats | Not possible from the server's data: the keys never leave the two browsers. |
| The server handing out a false key for a secret chat | The safety number. If both people see the same number, nobody is in between. |
| A forged web page in another site, clickjacking, injected script | Strict Content Security Policy (no inline script), `frame-ancestors 'none'`, same-origin checks on every state-changing request and on the event stream, user text only ever placed as text. |
| A flaw in the program being used to reach the rest of the machine | It refuses to run as root, keeps its data readable by its own account only (0700/0600), and `contrib/tebektalk.service` confines it further (read-only system, only its data directory writable, no new privileges, restricted system calls). |

## A server that has been taken over

End-to-end encryption protects stored secret chats, but the web client's
code comes from the server. Someone who has replaced the server program can
send browsers a client that leaks what they type from then on. No web
application can prevent this; only installed apps with signed updates can,
and they are planned. What Tebektalk does:

- The web client is compiled into the program; there are no separate files
  to alter. Changing it means replacing the binary.
- Releases are built reproducibly and carry a signed build provenance
  (Sigstore through GitHub). Check a download with
  `sha256sum -c SHA256SUMS` and
  `gh attestation verify FILE --repo EchoNull0/tebektalk`.
- The running server prints its version and the SHA-256 of its own binary
  at start (and `tebektalk version` does): compare it with the release's
  `SHA256SUMS`. A different value means the binary is not the release.
- CI checks on every change that two builds in different places give the
  same bytes, so anyone can rebuild a release from the source and compare.

## Known limits

- Files cannot be sent in secret chats yet (text only).
- A secret chat lives in one browser: a new device starts without its
  history (as in Telegram's secret chats). Clearing site data deletes it.
- Notifications go through the browser maker's push service (Google,
  Mozilla, Apple, Microsoft); their content is encrypted for the browser.
  For secret chats they say only that a message is waiting.
