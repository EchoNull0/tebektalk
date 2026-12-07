// Previews of pictures, made in the uploader's browser so the server never
// decodes an image. A preview is at most 640×480 (twice the size it is shown
// at) and MAX bytes; anything that fails just leaves the picture without one.
(function () {
  "use strict";
  // Must match thumb_type and MAX_THUMB in src/files.rs.
  const TYPES = ["image/png", "image/jpeg", "image/webp"];
  const MAX = 128 * 1024;
  const BOX_W = 640, BOX_H = 480;

  // The size of a w×h picture scaled down to fit the box (never up).
  function fit(w, h, bw = BOX_W, bh = BOX_H) {
    const s = Math.min(1, bw / w, bh / h);
    return [Math.max(1, Math.round(w * s)), Math.max(1, Math.round(h * s))];
  }

  // Small pictures are shown whole.
  function wanted(type, size, w, h) {
    return TYPES.includes(type) && (size > MAX || w > BOX_W || h > BOX_H);
  }

  function toBlob(canvas, type, quality) {
    return new Promise((resolve) => canvas.toBlob(resolve, type, quality));
  }

  // { blob, w, h } for `file`, or null when none is needed or possible.
  async function make(file) {
    if (!TYPES.includes(file.type) || typeof createImageBitmap !== "function") return null;
    let bmp;
    try { bmp = await createImageBitmap(file); } catch (_) { return null; }
    try {
      const w = bmp.width, h = bmp.height;
      if (!wanted(file.type, file.size, w, h)) return null;
      const [tw, th] = fit(w, h);
      const canvas = document.createElement("canvas");
      canvas.width = tw;
      canvas.height = th;
      const g = canvas.getContext("2d");
      g.imageSmoothingQuality = "high";
      g.drawImage(bmp, 0, 0, tw, th);
      // WebP keeps transparency; browsers that cannot write it (older Safari)
      // hand back PNG, so fall back to JPEG on white.
      let blob = await toBlob(canvas, "image/webp", 0.8);
      if (!blob || blob.type !== "image/webp") {
        g.globalCompositeOperation = "destination-over";
        g.fillStyle = "#fff";
        g.fillRect(0, 0, tw, th);
        blob = await toBlob(canvas, "image/jpeg", 0.8);
      }
      if (blob && blob.size > MAX) blob = await toBlob(canvas, blob.type, 0.5);
      if (!blob || blob.size > MAX || !TYPES.includes(blob.type)) return null;
      return { blob, w, h };
    } finally {
      bmp.close?.();
    }
  }

  // Stores a preview for uploaded file `id`; a failure is not an error.
  async function attach(id, file) {
    try {
      const t = await make(file);
      if (!t) return;
      await fetch(`/api/thumbs/${id}?w=${t.w}&h=${t.h}`, {
        method: "POST",
        credentials: "same-origin",
        headers: { "content-type": t.blob.type },
        body: t.blob,
      });
    } catch (_) { /* the picture is shown whole instead */ }
  }

  window.Thumb = { fit, wanted, make, attach, MAX };
})();
