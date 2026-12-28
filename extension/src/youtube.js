// YouTube qualities from the page itself, the way IDM lists them at once: the page's
// player already holds every format (height, codec, fps, exact byte size), so the menu
// needs no yt-dlp run. The download still goes through SDM's yt-dlp with the picked
// quality key ("h1080", "audio"), which also handles YouTube's signed stream addresses.
//
// A plain script (no modules): loaded before content.js (the button), in YouTube's own
// page before youtube_main.js (which answers the button), and by background.js. It
// leaves one global, `sdmYouTube`.
(() => {

  /** The video id of a YouTube watch, shorts, embed, live or youtu.be address ("" if none). */
  function youtubeId(url) {
    let u;
    try {
      u = new URL(url);
    } catch {
      return "";
    }
    const host = u.hostname.toLowerCase().replace(/^(www|m|music)\./, "");
    const ok = (id) => (/^[\w-]{11}$/.test(id || "") ? id : "");
    if (host === "youtu.be") return ok(u.pathname.split("/")[1]);
    if (host !== "youtube.com" && host !== "youtube-nocookie.com") return "";
    if (u.pathname === "/watch") return ok(u.searchParams.get("v"));
    const m = /^\/(shorts|embed|live|v)\/([\w-]{11})/.exec(u.pathname);
    return m ? m[2] : "";
  }

  /**
   * Runs in the page (scripting.executeScript, world MAIN): the player data for video `id`,
   * reduced to what the menu needs, or null. Every player on the page is asked (the watch
   * player, Shorts, a thumbnail's hover preview); the first page load's data is the fallback.
   * Must stay self-contained: it is serialised into the page.
   */
  function readYouTubePlayer(id) {
    const found = [];
    for (const p of document.querySelectorAll(".html5-video-player, #movie_player, #shorts-player")) {
      try {
        const r = typeof p.getPlayerResponse === "function" ? p.getPlayerResponse() : null;
        if (r) found.push(r);
      } catch {
        /* a player that is not ready */
      }
    }
    if (window.ytInitialPlayerResponse) found.push(window.ytInitialPlayerResponse);
    const r = found.find((x) => x && x.videoDetails && x.videoDetails.videoId === id && x.streamingData);
    if (!r) return null;
    const sd = r.streamingData;
    const pick = (f) => ({
      itag: f.itag,
      mimeType: String(f.mimeType || ""),
      bitrate: Number(f.bitrate) || 0,
      averageBitrate: Number(f.averageBitrate) || 0,
      width: Number(f.width) || 0,
      height: Number(f.height) || 0,
      fps: Number(f.fps) || 0,
      contentLength: Number(f.contentLength) || 0,
      qualityLabel: String(f.qualityLabel || ""),
      audioDefault: f.audioTrack ? !!f.audioTrack.audioIsDefault : true,
      drc: !!f.isDrc,
    });
    return {
      title: String(r.videoDetails.title || ""),
      seconds: Number(r.videoDetails.lengthSeconds) || 0,
      live: !!r.videoDetails.isLive,
      formats: [...(sd.formats || []), ...(sd.adaptiveFormats || [])].map(pick),
    };
  }

  function human(n) {
    const U = ["B", "KB", "MB", "GB", "TB"];
    let v = n;
    let i = 0;
    while (v >= 1024 && i < U.length - 1) {
      v /= 1024;
      i++;
    }
    return i === 0 ? `${n} B` : `${v.toFixed(1)} ${U[i]}`;
  }

  /**
   * Menu choices from `readYouTubePlayer` data, like SDM's own list from yt-dlp: one per
   * height (its highest bitrate; the size adds the audio it will be joined with), then
   * "Audio only". Keys are SDM quality keys. Live streams give none (SDM's lookup decides).
   */
  function youtubeChoices(d) {
    if (!d || d.live || !Array.isArray(d.formats)) return [];
    const codecs = (f) => (/codecs="([^"]*)"/.exec(f.mimeType)?.[1] || "").split(",").map((c) => c.trim()).filter(Boolean);
    const codec = (f) => (codecs(f)[0] || "").split(".")[0];
    const container = (f) => /^\w+\/(\w+)/.exec(f.mimeType)?.[1] || "";
    const rate = (f) => f.averageBitrate || f.bitrate || 0;
    const size = (f) => f.contentLength || (d.seconds && rate(f) ? Math.round((rate(f) / 8) * d.seconds) : 0);
    const isVideo = (f) => f.mimeType.startsWith("video/") && f.height > 0;
    const muxed = (f) => isVideo(f) && codecs(f).length > 1;

    // The sound yt-dlp joins and "Audio only" fetches: m4a first (SDM asks for ba[ext=m4a]).
    const audios = d.formats.filter((f) => f.mimeType.startsWith("audio/") && f.audioDefault && !f.drc);
    const m4a = audios.filter((f) => container(f) === "mp4");
    const audio = (m4a.length ? m4a : audios).reduce((a, b) => (!a || rate(b) > rate(a) ? b : a), null);

    const byHeight = new Map();
    for (const f of d.formats) {
      if (!isVideo(f)) continue;
      const cur = byHeight.get(f.height);
      if (!cur || rate(f) > rate(cur)) byHeight.set(f.height, f);
    }
    const out = [...byHeight.entries()]
      .sort((a, b) => b[0] - a[0])
      .map(([h, f]) => {
        const own = size(f);
        const total = own && !muxed(f) && audio && size(audio) ? own + size(audio) : own;
        const detail = [container(f), codec(f)];
        if (f.fps > 30) detail.push(`${f.fps} fps`);
        if (total) detail.push(`~${human(total)}`);
        const label = /^(\d+p)/.exec(f.qualityLabel)?.[1] || `${h}p`;
        return { key: `h${h}`, label, detail: detail.filter(Boolean).join(" · "), size: total || null };
      });
    if (audio) {
      const detail = [container(audio) === "mp4" ? "m4a" : container(audio), codec(audio)];
      if (size(audio)) detail.push(`~${human(size(audio))}`);
      out.push({ key: "audio", label: "Audio only", detail: detail.filter(Boolean).join(" · "), size: size(audio) || null });
    }
    return out;
  }

  globalThis.sdmYouTube = Object.freeze({ youtubeId, readYouTubePlayer, youtubeChoices });
})();
