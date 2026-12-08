// "… is typing" in a chat: telling the others while writing, and showing
// who else is. Nothing is stored anywhere: the server passes each note on
// only to the chat's members who have the chat open at that moment.
(function () {
  "use strict";
  // A note at most this often per chat while writing (the server drops
  // notes closer together than 2 s, src/limit.rs TYPING_EVERY).
  const SEND_EVERY = 3000;
  // How long a note is shown: long enough that one lost note does not make
  // the line blink, short enough that someone who stopped soon drops off.
  const SHOW_FOR = 6000;

  // Decides when writing in a chat is worth a note: some text, and not
  // within SEND_EVERY of the last one. `post(channel)` sends it.
  function notifier(post) {
    const last = new Map();
    return {
      input(channel, text, now = Date.now()) {
        if (channel == null || !text.trim()) return false;
        if (now - (last.get(channel) ?? -Infinity) < SEND_EVERY) return false;
        last.set(channel, now);
        post(channel);
        return true;
      },
      // After sending a message, the next keystroke is news again.
      sent(channel) { last.delete(channel); },
    };
  }

  // Who is typing where, each until SHOW_FOR after their last note.
  function board() {
    const chats = new Map(); // channel -> Map(user -> until)
    const prune = (channel, now) => {
      const m = chats.get(channel);
      if (!m) return null;
      for (const [u, until] of m) if (until <= now) m.delete(u);
      if (!m.size) { chats.delete(channel); return null; }
      return m;
    };
    return {
      seen(channel, user, now = Date.now()) {
        if (!chats.has(channel)) chats.set(channel, new Map());
        const m = chats.get(channel);
        m.set(user, now + SHOW_FOR); // a Map keeps who started first, first
      },
      // Their message arrived: they are no longer writing it.
      clear(channel, user) {
        const m = chats.get(channel);
        if (m) { m.delete(user); if (!m.size) chats.delete(channel); }
      },
      who(channel, now = Date.now()) {
        const m = prune(channel, now);
        return m ? [...m.keys()] : [];
      },
      // When the line for `channel` next changes on its own, or null.
      next(channel, now = Date.now()) {
        const m = prune(channel, now);
        return m ? Math.min(...m.values()) : null;
      },
    };
  }

  function text(names) {
    const n = names.length;
    if (n === 0) return "";
    if (n === 1) return `${names[0]} is typing…`;
    if (n === 2) return `${names[0]} and ${names[1]} are typing…`;
    if (n === 3) return `${names[0]}, ${names[1]} and ${names[2]} are typing…`;
    return `${names[0]}, ${names[1]} and ${n - 2} others are typing…`;
  }

  window.Typing = { notifier, board, text, SEND_EVERY, SHOW_FOR };
})();
