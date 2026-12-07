// Tebektalk service worker: shows Web Push notifications and opens the chat
// when one is clicked. It caches nothing.
"use strict";

self.addEventListener("push", (ev) => {
  let n = {};
  try { n = ev.data ? ev.data.json() : {}; } catch (_) { /* not JSON */ }
  const title = n.title || "Tebektalk";
  ev.waitUntil(self.registration.showNotification(title, {
    body: n.body || "",
    tag: n.tag || "tebektalk",
    renotify: true,
    icon: "/icons/icon-192.png",
    // Android's status bar shows only the shape (alpha) of the badge.
    badge: "/icons/badge-96.png",
    data: { channel_id: n.channel_id || null, secret_chat: n.secret_chat || null },
  }));
});

self.addEventListener("notificationclick", (ev) => {
  ev.notification.close();
  const id = ev.notification.data && ev.notification.data.channel_id;
  const secret = ev.notification.data && ev.notification.data.secret_chat;
  ev.waitUntil((async () => {
    const wins = await self.clients.matchAll({ type: "window", includeUncontrolled: true });
    for (const w of wins) {
      if (new URL(w.url).origin === self.location.origin) {
        await w.focus();
        if (id) w.postMessage({ open: id });
        if (secret) w.postMessage({ open_secret: secret });
        return;
      }
    }
    await self.clients.openWindow(id ? "/?c=" + id : secret ? "/?s=" + secret : "/");
  })());
});
