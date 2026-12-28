// Checks extension/src/youtube.js: the download button's YouTube qualities, read from the
// page's player instead of a yt-dlp run.
//
//  - video ids from every kind of YouTube address;
//  - one choice per height, best bitrate, sizes with the joined audio, "Audio only" (m4a,
//    the default track), labels from the player ("1080p" for a vertical 1080×1920 Short);
//  - live streams give none (SDM's own lookup decides).
//
// Usage: node tests/youtube_formats_check.mjs [--live]   (exit code 0 = pass)
//   --live also reads a real YouTube page's player data (Blender's Big Buck Bunny).
import { dirname, join } from "node:path";
import { readFileSync } from "node:fs";
import { runInThisContext } from "node:vm";
import { fileURLToPath } from "node:url";

const root = join(dirname(fileURLToPath(import.meta.url)), "..");
// A plain script that leaves `sdmYouTube` (as in the extension).
runInThisContext(readFileSync(join(root, "extension/src/youtube.js"), "utf8"));
const { youtubeId, youtubeChoices, readYouTubePlayer } = globalThis.sdmYouTube;

const checks = [];
const check = (name, ok, info) => checks.push([name, !!ok, info]);

const id = "aqz-KE-bpKQ";
check("watch address", youtubeId(`https://www.youtube.com/watch?v=${id}&t=10`) === id);
check("short address", youtubeId(`https://youtu.be/${id}?si=x`) === id);
check("shorts, embed, live", [`https://youtube.com/shorts/${id}`, `https://www.youtube-nocookie.com/embed/${id}`, `https://m.youtube.com/live/${id}`].every((u) => youtubeId(u) === id));
check("not a video", ["https://www.youtube.com/", "https://www.youtube.com/watch?v=short", "https://evil.example/watch?v=aqz-KE-bpKQ", "nonsense"].every((u) => youtubeId(u) === ""));

const fmt = (o) => ({ itag: 0, bitrate: 0, averageBitrate: 0, width: 0, height: 0, fps: 0, contentLength: 0, qualityLabel: "", audioDefault: true, drc: false, ...o });
const data = {
  title: "Film",
  seconds: 600,
  live: false,
  formats: [
    fmt({ itag: 18, mimeType: 'video/mp4; codecs="avc1.42001E, mp4a.40.2"', height: 360, bitrate: 500000, contentLength: 30000000, qualityLabel: "360p" }),
    fmt({ itag: 137, mimeType: 'video/mp4; codecs="avc1.640028"', height: 1080, fps: 60, bitrate: 4000000, contentLength: 300000000, qualityLabel: "1080p60" }),
    fmt({ itag: 248, mimeType: 'video/webm; codecs="vp9"', height: 1080, bitrate: 2500000, contentLength: 180000000, qualityLabel: "1080p" }),
    fmt({ itag: 313, mimeType: 'video/webm; codecs="vp9"', height: 2160, bitrate: 16000000, qualityLabel: "2160p" }),
    fmt({ itag: 140, mimeType: 'audio/mp4; codecs="mp4a.40.2"', bitrate: 130000, contentLength: 9700000 }),
    fmt({ itag: 251, mimeType: 'audio/webm; codecs="opus"', bitrate: 160000, contentLength: 11000000 }),
    fmt({ itag: 139, mimeType: 'audio/mp4; codecs="mp4a.40.5"', bitrate: 200000, contentLength: 15000000, audioDefault: false }),
  ],
};
const c = youtubeChoices(data);
check("one choice per height, highest first, then audio", c.map((x) => x.key).join() === "h2160,h1080,h360,audio", c);
check("the highest bitrate at a height wins", c[1].detail.startsWith("mp4 · avc1 · 60 fps"), c[1]);
check("sizes include the audio they are joined with", c[1].size === 309700000, c[1]);
check("a size missing is estimated from bitrate × length", c[0].size === 16000000 / 8 * 600 + 9700000, c[0]);
check("a combined format keeps its own size", c[2].size === 30000000, c[2]);
check("audio only is the default m4a track", c[3].label === "Audio only" && c[3].detail.startsWith("m4a · mp4a") && c[3].size === 9700000, c[3]);
check("labels come from the player", c[1].label === "1080p" && c[0].label === "2160p");
const short = youtubeChoices({ ...data, formats: [fmt({ mimeType: 'video/mp4; codecs="avc1"', width: 1080, height: 1920, bitrate: 1, qualityLabel: "1080p" })] });
check("a vertical Short reads 1080p but keeps its pixel height as the key", short[0].label === "1080p" && short[0].key === "h1920", short);
check("live streams give none", youtubeChoices({ ...data, live: true }).length === 0);
check("no data gives none", youtubeChoices(null).length === 0);

if (process.argv.includes("--live")) {
  const html = await (await fetch(`https://www.youtube.com/watch?v=${id}`, { headers: { "accept-language": "en" } })).text();
  const start = html.indexOf("ytInitialPlayerResponse = ");
  let player = null;
  if (start >= 0) {
    // The object ends where its braces balance (strings may hold braces).
    let i = html.indexOf("{", start);
    let depth = 0;
    let inStr = false;
    for (let j = i; j < html.length; j++) {
      const ch = html[j];
      if (inStr) {
        if (ch === "\\") j++;
        else if (ch === '"') inStr = false;
      } else if (ch === '"') inStr = true;
      else if (ch === "{") depth++;
      else if (ch === "}" && --depth === 0) {
        player = JSON.parse(html.slice(i, j + 1));
        break;
      }
    }
  }
  globalThis.window = { ytInitialPlayerResponse: player };
  globalThis.document = { querySelectorAll: () => [] };
  const live = readYouTubePlayer(id);
  const lc = youtubeChoices(live);
  console.log(`live: ${live?.title} (${live?.formats.length} formats)`);
  for (const x of lc) console.log(`  ${x.label.padEnd(11)} ${x.detail}`);
  check("live: the page's player lists 1080p and audio", lc.some((x) => x.key === "h1080") && lc.some((x) => x.key === "audio"), live && live.formats.slice(0, 3));
  check("live: every quality has a size", lc.length > 0 && lc.every((x) => x.size > 0));
}

let failed = 0;
for (const [name, ok, info] of checks) {
  console.log(`${ok ? "ok  " : "FAIL"} ${name}`);
  if (!ok) {
    failed++;
    if (info !== undefined) console.log("     " + JSON.stringify(info));
  }
}
if (failed) process.exit(1);
console.log(`youtube formats: ${checks.length} checks passed`);
