// Tebektalk inquiry widget loader. Put on a website:
//   <script src="https://CHAT.EXAMPLE/embed.js" async data-label="문의하기"></script>
// It adds a button that opens the inquiry window (a frame served by the
// Tebektalk server). Nothing from the host page is read or sent.
(function () {
  "use strict";
  var me = document.currentScript;
  if (!me || window.__tebektalkWidget) return;
  window.__tebektalkWidget = true;
  var base = new URL(me.src).origin;
  var label = me.getAttribute("data-label") || "문의하기";

  var btn = document.createElement("button");
  btn.type = "button";
  btn.textContent = label;
  btn.setAttribute("aria-expanded", "false");
  btn.id = "tebektalk-widget-button";
  var b = btn.style;
  b.position = "fixed"; b.right = "20px"; b.bottom = "20px"; b.zIndex = "2147483646";
  b.padding = "12px 18px"; b.border = "0"; b.borderRadius = "24px"; b.cursor = "pointer";
  b.background = "#2d5fd3"; b.color = "#fff"; b.font = "600 15px system-ui, sans-serif";
  b.boxShadow = "0 4px 14px rgba(0,0,0,.25)";

  var frame = null;
  btn.addEventListener("click", function () {
    if (!frame) {
      frame = document.createElement("iframe");
      frame.src = base + "/widget";
      frame.title = label;
      frame.id = "tebektalk-widget-frame";
      var f = frame.style;
      f.position = "fixed"; f.right = "20px"; f.bottom = "76px"; f.zIndex = "2147483647";
      f.width = "min(380px, calc(100vw - 40px))"; f.height = "min(560px, calc(100vh - 110px))";
      f.border = "1px solid #d5d8de"; f.borderRadius = "12px"; f.background = "#fff";
      f.boxShadow = "0 8px 28px rgba(0,0,0,.25)";
      document.body.appendChild(frame);
    } else {
      frame.hidden = !frame.hidden;
    }
    btn.setAttribute("aria-expanded", String(!frame.hidden));
  });
  function add() { document.body.appendChild(btn); }
  if (document.body) add(); else document.addEventListener("DOMContentLoaded", add);
})();
