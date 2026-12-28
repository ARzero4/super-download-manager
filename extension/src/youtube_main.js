// Runs in YouTube's own page (manifest content script, world "MAIN"), after youtube.js.
// The download button (content.js, in the extension's isolated world) cannot see the
// page's player; this answers it there and then, so the quality list needs no trip
// through the extension's background (which may be asleep) and no yt-dlp run.
//
// Question:  window event "sdm:yt-ask",    detail = JSON {n, id}
// Answer:    window event "sdm:yt-answer", detail = JSON {n, data} (data: see
//            readYouTubePlayer in youtube.js; null while the player has nothing yet)
// Only JSON strings cross between the two worlds.
(() => {
  const yt = globalThis.sdmYouTube;
  try {
    delete globalThis.sdmYouTube; // keep nothing of ours on the page's window
  } catch {
    /* frozen global: harmless */
  }
  if (!yt) return;
  addEventListener("sdm:yt-ask", (e) => {
    let q;
    try {
      q = JSON.parse(String(e.detail));
    } catch {
      return;
    }
    if (!q || typeof q.id !== "string" || typeof q.n !== "number") return;
    let data = null;
    try {
      data = yt.readYouTubePlayer(q.id);
    } catch {
      /* a player in the middle of changing videos */
    }
    dispatchEvent(new CustomEvent("sdm:yt-answer", { detail: JSON.stringify({ n: q.n, data }) }));
  });
})();
