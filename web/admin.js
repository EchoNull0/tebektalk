// Administration panel (admins only) and changing one's own password.
// Uses app.js's globals: $, el, api, S. Text from users goes in as text only.
"use strict";
(function () {
  const ROLES = ["admin", "member", "guest"];

  function status(text) { $("admin-status").textContent = text || ""; }

  function signsInWith(u) {
    if (u.bot) return "bot token";
    const ways = [];
    if (u.password) ways.push("password");
    if (u.company_account) ways.push("company account");
    if (u.waiting_for_claim) ways.push("company account (imported, not yet signed in)");
    return ways.join(", ") || "nothing yet";
  }

  async function update(id, body) {
    try {
      await api("POST", `/api/admin/users/${id}`, body);
      await refresh();
    } catch (e) {
      status(e.message);
      await refresh();
    }
  }

  function userRow(u) {
    const tr = el("tr", { "data-user": u.name });
    if (u.disabled) tr.classList.add("off");
    tr.append(el("td", {}, el("strong", { text: u.name }), el("br"), u.display_name));
    const self = u.id === S.me.id;
    const role = el("select", { "aria-label": `Role of ${u.name}` });
    for (const r of ROLES) role.append(el("option", { value: r, text: r }));
    role.value = u.role;
    role.disabled = self;
    role.addEventListener("change", () => update(u.id, { role: role.value }));
    tr.append(el("td", {}, role));
    tr.append(el("td", { text: signsInWith(u) + (u.disabled ? " · turned off" : "") }));
    const actions = el("td");
    if (!self) {
      const off = el("button", { type: "button", class: "link toggle", text: u.disabled ? "Turn on" : "Turn off" });
      off.addEventListener("click", () => {
        if (!u.disabled && !confirm(`Turn off ${u.name}? They are signed out at once and cannot sign in.`)) return;
        update(u.id, { disabled: !u.disabled });
      });
      actions.append(off);
      if (!u.bot) {
        const pw = el("button", { type: "button", class: "link set-password", text: "Set password" });
        pw.addEventListener("click", async () => {
          const p = prompt(`New password for ${u.name} (at least 8 characters). They will be signed out everywhere.`);
          if (!p) return;
          try {
            await api("POST", `/api/admin/users/${u.id}/password`, { password: p });
            status(`Password set for ${u.name}.`);
            await refresh();
          } catch (e) { status(e.message); }
        });
        actions.append(" ", pw);
      }
    }
    tr.append(actions);
    return tr;
  }

  function auditLine(a) {
    const when = new Date(a.at * 1000).toLocaleString();
    let what = a.action;
    if (a.action === "user_updated" && a.detail) {
      const parts = [];
      if (a.detail.role && a.detail.role[0] !== a.detail.role[1]) parts.push(`role ${a.detail.role[0]} → ${a.detail.role[1]}`);
      if (a.detail.disabled && a.detail.disabled[0] !== a.detail.disabled[1]) parts.push(a.detail.disabled[1] ? "turned off" : "turned on");
      what = parts.join(", ") || "updated";
    } else if (a.action === "password_set") what = "password set";
    else if (a.action === "user_created") what = `added (${a.detail && a.detail.role})`;
    else if (a.action === "own_password_changed") what = "changed own password";
    return el("li", { text: `${when} · ${a.actor_name || "?"} · ${a.target_name || ""}: ${what}` });
  }

  async function refresh() {
    if ($("admin").hidden) return;
    try {
      const [{ users }, { entries }] = await Promise.all([
        api("GET", "/api/admin/users"),
        api("GET", "/api/admin/audit"),
      ]);
      $("admin-users").tBodies[0].replaceChildren(...users.map(userRow));
      $("admin-audit").replaceChildren(...entries.map(auditLine));
    } catch (e) {
      status(e.message);
    }
  }

  function open() {
    $("admin").hidden = false;
    $("app").classList.add("admin-open");
    status("");
    refresh();
  }

  function close() {
    $("admin").hidden = true;
    $("app").classList.remove("admin-open");
  }

  $("admin-open").addEventListener("click", () => ($("admin").hidden ? open() : close()));
  $("admin-close").addEventListener("click", close);
  $("admin-new").addEventListener("submit", async (ev) => {
    ev.preventDefault();
    try {
      await api("POST", "/api/users", {
        name: $("admin-new-name").value.trim().toLowerCase(),
        display_name: $("admin-new-display").value.trim(),
        role: $("admin-new-role").value,
        password: $("admin-new-password").value,
      });
      status(`Added ${$("admin-new-name").value.trim().toLowerCase()}.`);
      $("admin-new").reset();
      await refresh();
    } catch (e) { status(e.message); }
  });

  $("password-change").addEventListener("click", async () => {
    const current = prompt("Current password");
    if (current == null) return;
    const next = prompt("New password (at least 8 characters). Your other sessions will be signed out.");
    if (!next) return;
    try {
      await api("POST", "/api/me/password", { current, new: next });
      alert("Password changed.");
    } catch (e) { alert(e.message); }
  });

  window.Admin = {
    start() {
      $("admin-open").hidden = S.me.role !== "admin";
      // Shown to everyone; for a company account the server says there is
      // no password here to change.
      $("password-change").hidden = false;
      if (S.me.role !== "admin") close();
      else refresh();
    },
    refresh,
  };
})();
