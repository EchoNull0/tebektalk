// Inquiry guide in the website frame. It answers from the guide's fixed
// texts and collects an inquiry, which the server mails to the company.
// No account, no live staff; nothing is kept here after sending.
"use strict";

const $ = (id) => document.getElementById(id);
let SC = null;          // the guide (scenario) from the server
let mode = "menu";      // "menu" | "field" | "confirm" | "sending" | "done"
let step = 0;           // index of the field being asked
let form = {};

function say(text, cls) {
  const li = document.createElement("li");
  if (cls) li.className = cls;
  li.textContent = text;
  $("messages").append(li);
  $("messages").scrollTop = $("messages").scrollHeight;
}

function choices(list) {
  $("choices").replaceChildren(...list.map(([label, act]) => {
    const b = document.createElement("button");
    b.type = "button";
    b.textContent = label;
    b.addEventListener("click", () => { say(label, "mine"); act(); });
    return b;
  }));
}

function menu() {
  mode = "menu";
  choices(SC.options.map((o) => [o.label, () => pick(o)]));
}

function pick(o) {
  if (o.action === "inquiry") return startInquiry();
  say(o.reply);
  menu();
}

function startInquiry() {
  mode = "field";
  step = 0;
  form = {};
  ask();
}

function ask() {
  const f = SC.fields[step];
  say(f.ask + (f.required ? "" : " (건너뛰려면 '없음')"));
  choices(f.required ? [["처음으로", menu]] : [["없음", () => answer("")], ["처음으로", menu]]);
  $("compose").focus();
}

function isEmail(s) { return /^[^\s@<>()[\]\\,;:"]+@[^\s@<>()[\]\\,;:"]+\.[^\s@<>()[\]\\,;:"]+$/.test(s); }
function isPhone(s) { return /^[0-9 +\-().]+$/.test(s) && (s.match(/[0-9]/g) || []).length >= 8 && (s.match(/[0-9]/g) || []).length <= 15; }

function answer(text) {
  const f = SC.fields[step];
  const v = text.trim() === "없음" && !f.required ? "" : text.trim();
  const max = f.max || 500;
  if (f.required && !v) { say("꼭 필요한 항목이에요. 다시 적어 주세요."); return; }
  if ([...v].length > max) { say(`${max}자 이내로 적어 주세요.`); return; }
  if (v && f.kind === "contact" && !isEmail(v) && !isPhone(v)) {
    say("이메일 주소나 전화번호 형식으로 적어 주세요. (예: name@company.com, 010-1234-5678)");
    return;
  }
  if (v) form[f.key] = v;
  step++;
  if (step < SC.fields.length) { ask(); return; }
  confirmForm();
}

function confirmForm() {
  mode = "confirm";
  const lines = SC.fields.filter((f) => form[f.key]).map((f) => `${f.label || f.key}: ${form[f.key]}`);
  say("이 내용으로 보낼까요?\n\n" + lines.join("\n"));
  choices([["보내기", submit], ["다시 쓰기", startInquiry], ["취소", () => { say("취소했습니다."); menu(); }]]);
}

async function submit() {
  mode = "sending";
  choices([]);
  try {
    const r = await fetch("/api/inquiry", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ fields: form }),
      credentials: "omit",
    });
    if (!r.ok) {
      let msg = r.statusText;
      try { msg = (await r.json()).error || msg; } catch (_) { /* empty */ }
      throw new Error(msg);
    }
    mode = "done";
    form = {};
    say(SC.done);
    choices([["처음으로", menu]]);
  } catch (e) {
    say(`보내지 못했습니다: ${e.message}`, "error");
    choices([["다시 보내기", submit], ["처음으로", menu]]);
    mode = "confirm";
  }
}

// Typed text: an answer while filling the form; otherwise matched against
// the menu like the guide's keys.
function typed(text) {
  if (mode === "field") return answer(text);
  if (mode === "confirm" || mode === "sending") return;
  const t = text.trim().toLowerCase();
  const hit = SC.options.find((o) => o.keys.some((k) => {
    const key = k.toLowerCase();
    return t === key || ([...key].length >= 2 && t.includes(key));
  }));
  if (hit) pick(hit); else { say(SC.fallback); menu(); }
}

$("composer").addEventListener("submit", (ev) => {
  ev.preventDefault();
  const text = $("compose").value;
  if (!text.trim()) return;
  $("compose").value = "";
  say(text, "mine");
  typed(text);
});

$("compose").addEventListener("keydown", (ev) => {
  if (ev.key === "Enter" && !ev.shiftKey && !ev.isComposing && ev.keyCode !== 229) {
    ev.preventDefault();
    $("composer").requestSubmit();
  }
});

(async () => {
  let cfg = { enabled: false };
  try { cfg = await (await fetch("/api/widget/config", { credentials: "omit" })).json(); } catch (_) { /* off */ }
  if (!cfg.enabled) {
    $("closed").hidden = false;
    $("composer").hidden = true;
    return;
  }
  SC = cfg.scenario;
  $("title").textContent = SC.title;
  document.title = SC.title;
  if (SC.notice) say(SC.notice, "note");
  say(SC.greeting);
  menu();
})();
