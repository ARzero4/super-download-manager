// Build browser-specific extension folders: node build.mjs  ->  dist/chromium, dist/firefox
import { execFileSync } from "node:child_process";
import { cpSync, mkdirSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const root = dirname(fileURLToPath(import.meta.url));

// Refuse to build an extension whose scripts don't parse: background.js is an ES module
// (manifest "type": "module"), where a duplicate top-level declaration is a SyntaxError
// that silently disables the whole extension (2026-12-06).
const base0 = JSON.parse(readFileSync(join(root, "manifest.base.json"), "utf8"));
const modules = new Set([base0.background?.service_worker, ...(base0.background?.scripts ?? []), ...Object.values(base0).flatMap((v) => [v?.background?.service_worker, ...(v?.background?.scripts ?? [])])].filter(Boolean));
for (const f of readdirSync(join(root, "src")).filter((f) => f.endsWith(".js"))) {
  // Background modules, and the modules they import (files with import/export lines).
  const asModule = modules.has(f) || (base0.background?.type === "module" && f === "background.js") || /^(import|export)\s/m.test(readFileSync(join(root, "src", f), "utf8"));
  const args = asModule ? ["--input-type=module", "--check"] : ["--check", join(root, "src", f)];
  try {
    execFileSync(process.execPath, args, { input: asModule ? readFileSync(join(root, "src", f)) : undefined, stdio: ["pipe", "pipe", "pipe"] });
  } catch (e) {
    console.error(`${f} doesn't parse:
${e.stderr?.toString() ?? e}`);
    process.exit(1);
  }
}

// dist/chromium and dist/firefox are for "Load unpacked" (what install-dev and the app
// folder ship). dist/store-* are the store uploads: the same code with STORE_BUILD on,
// which leaves YouTube out (store policy).
const STORE_FILES = ["background.js", "content.js"];
const base = JSON.parse(readFileSync(join(root, "manifest.base.json"), "utf8"));
for (const store of [false, true]) {
  for (const target of ["chromium", "firefox"]) {
    const out = join(root, "dist", store ? `store-${target}` : target);
    rmSync(out, { recursive: true, force: true });
    mkdirSync(out, { recursive: true });
    cpSync(join(root, "src"), out, { recursive: true });
    if (store) {
      for (const f of STORE_FILES) {
        const text = readFileSync(join(out, f), "utf8");
        const flagged = text.replace("const STORE_BUILD = false;", "const STORE_BUILD = true;");
        if (flagged === text) {
          console.error(`${f}: "const STORE_BUILD = false;" not found`);
          process.exit(1);
        }
        writeFileSync(join(out, f), flagged);
      }
    }
    const { chromium, firefox, ...common } = base;
    const manifest = { ...common, ...(target === "chromium" ? chromium : firefox) };
    if (store) {
      // No YouTube in store builds: leave out the script that runs in YouTube's page.
      manifest.content_scripts = manifest.content_scripts.filter((c) => c.world !== "MAIN");
      rmSync(join(out, "youtube_main.js"), { force: true });
    }
    writeFileSync(join(out, "manifest.json"), JSON.stringify(manifest, null, 2));
    console.log(`built ${out}`);
  }
}
