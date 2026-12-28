// Checks the extension's link collector (`collectLinks` in extension/src/background.js)
// in headless Edge against a test page: links in an iframe, an open shadow root, plain-text
// URLs, a cut-off URL, a closed <details>, media, and a file host's "#name" links.
//
// The extension runs the collector in every frame (`allFrames: true`); here it is run in
// the page and in the iframe. Closed shadow roots need the extension API
// (`chrome.dom.openOrClosedShadowRoot`), so they are not covered by this page test.
//
// Usage: node tests/collector_check.mjs   (exit code 0 = pass)
import { readFileSync, writeFileSync, mkdtempSync } from "node:fs";
import { execFileSync } from "node:child_process";
import { tmpdir } from "node:os";
import { join, dirname } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const root = join(dirname(fileURLToPath(import.meta.url)), "..");
const src = readFileSync(join(root, "extension/src/background.js"), "utf8");

// Each function runs up to the next top-level function (counting braces would trip over
// the "}" inside the collector's regular expressions).
function fn(name, next) {
  const i = src.indexOf(`function ${name}(`);
  const j = src.indexOf(`function ${next}(`, i);
  if (i < 0 || j < 0) throw new Error(`${name} not found`);
  // Drop the doc comment that belongs to the next function.
  return src.slice(i, j).replace(/\/\*\*[^]*$/, "");
}

const code = [fn("collectLinks", "originOf"), fn("extOf", "nameHint"), fn("nameHint", "baseName")].join("\n");
const frame = `<a href="https://frame.example/inner.zip">in frame</a>`;
const page = `<!doctype html><html><body>
<a href="https://host.example/file1.zip">File one</a>
<a href="https://fh.example/abc123#Big_Set.part01.rar">part 1</a>
<a href="https://fh.example/def456#Big_Set.part02.rar">part 2</a>
<a href="https://site.example/d/9">Report 2026.pdf</a>
<details><summary>more</summary><a href="https://host.example/hidden.7z">hidden</a></details>
<p>Mirror: https://mirror.example/list.txt and www.example.org/plain.iso, cut https://cut.example/very/long...</p>
<video src="https://media.example/v.mp4"></video>
<picture><source media="(max-width: 1px)" srcset="https://img.example/upload/w_800,c_fill/p.jpg 800w, https://img.example/upload/w_1600,c_fill/p.jpg 1600w"><img src="https://img.example/p-small.jpg" alt="Photo"></picture>
<img src="data:image/gif;base64,R0lGODlhAQABAAAAACw=" data-src="https://img.example/lazy.webp" alt="lazy">
<a href="https://img.example/full/big.png"><img src="https://img.example/thumb/big.jpg" alt="thumb"></a>
<meta property="og:image" content="https://img.example/share.jpg">
<div id="host"></div>
<iframe id="f" srcdoc='${frame}'></iframe>
<pre id="out"></pre>
<script>
${code}
document.getElementById("host").attachShadow({ mode: "open" }).innerHTML = '<a href="https://shadow.example/s.rar">in shadow</a>';
window.onload = () => {
  try {
    const f = document.getElementById("f").contentWindow;
    const inner = f.eval("(" + collectLinks.toString() + ")(false)");
    const all = collectLinks(false).concat(inner).map((l) => ({ ...l, name: nameHint(l.url, l.text) }));
    const images = collectLinks(false, true);
    document.getElementById("out").textContent = "RESULT" + JSON.stringify({ all, images }) + "END";
  } catch (e) {
    document.getElementById("out").textContent = "ERROR " + e + " " + e.stack;
  }
};
</script></body></html>`;

const dir = mkdtempSync(join(tmpdir(), "sdm-collector-"));
const file = join(dir, "page.html");
writeFileSync(file, page);
const edge = ["C:/Program Files (x86)/Microsoft/Edge/Application/msedge.exe", "C:/Program Files/Microsoft/Edge/Application/msedge.exe"].find((p) => {
  try { readFileSync(p, { flag: "r" }).length; return true; } catch { return false; }
});
if (!edge) {
  console.log("SKIP: Edge not found");
  process.exit(0);
}
const dom = execFileSync(edge, ["--headless=new", "--disable-gpu", `--user-data-dir=${join(dir, "profile")}`, "--virtual-time-budget=3000", "--dump-dom", pathToFileURL(file).href], { encoding: "utf8", timeout: 240000 });
const m = dom.match(/<pre id="out">RESULT(.*?)END<\/pre>/s);
if (!m) {
  console.error("no result in the page:\n" + dom.slice(0, 2000));
  process.exit(1);
}
const { all: links, images } = JSON.parse(m[1].replace(/&amp;/g, "&").replace(/&lt;/g, "<").replace(/&gt;/g, ">").replace(/&quot;/g, '"'));
const by = Object.fromEntries(links.map((l) => [l.url, l]));
const img = Object.fromEntries(images.map((l) => [l.url, l]));
const checks = [
  ["plain link", by["https://host.example/file1.zip"]?.kind === "link"],
  ["file host #name", by["https://fh.example/abc123#Big_Set.part01.rar"]?.name === "Big_Set.part01.rar"],
  ["name from link text", by["https://site.example/d/9"]?.name === "Report 2026.pdf"],
  ["closed <details>", !!by["https://host.example/hidden.7z"]],
  ["plain-text URL", by["https://mirror.example/list.txt"]?.kind === "text"],
  ["bare www. URL", !!by["https://www.example.org/plain.iso"]],
  ["cut-off URL skipped", !links.some((l) => l.url.startsWith("https://cut.example"))],
  ["media", by["https://media.example/v.mp4"]?.kind === "media"],
  ["open shadow root", !!by["https://shadow.example/s.rar"]],
  ["iframe", !!by["https://frame.example/inner.zip"]],
  ["page grab leaves pictures out", !by["https://img.example/share.jpg"] && !by["https://img.example/p-small.jpg"]],
  ["images: largest srcset (URL with commas)", !!img["https://img.example/upload/w_1600,c_fill/p.jpg"] && !img["https://img.example/p-small.jpg"]],
  ["images: lazy data-src", !!img["https://img.example/lazy.webp"]],
  ["images: linked full size and its thumbnail", !!img["https://img.example/full/big.png"] && !!img["https://img.example/thumb/big.jpg"]],
  ["images: share image", !!img["https://img.example/share.jpg"]],
  ["images: no other links", !img["https://host.example/file1.zip"] && !img["https://media.example/v.mp4"]],
  ["images: ticked", images.length > 0 && images.every((l) => l.checked === true)],
];
let failed = 0;
for (const [name, ok] of checks) {
  console.log(`${ok ? "ok  " : "FAIL"} ${name}`);
  if (!ok) failed++;
}
if (failed) {
  console.log(JSON.stringify(links, null, 1));
  process.exit(1);
}
console.log(`collector: ${checks.length} checks passed (${links.length} links)`);
