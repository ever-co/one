// The console's size budget: every chunk of the built app, gzipped, against `size-budget.json`. Run
// after `pnpm --filter @ever-one/app build`; exits 1 when a chunk is over. A page is its own lazy
// chunk, so a page that grows past the page budget fails here, not in a person's browser.
import { readdirSync, readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { gzipSync } from "node:zlib";

const app = join(dirname(fileURLToPath(import.meta.url)), "..");
const assets = join(app, "dist", "assets");
const budget = JSON.parse(readFileSync(join(app, "size-budget.json"), "utf8"));
const html = readFileSync(join(app, "dist", "index.html"), "utf8");
const entry = /src="\/assets\/([^"]+\.js)"/.exec(html)?.[1];

const kib = (bytes) => bytes / 1024;
// `resources-DVY-yiwG.js` → `resources`: the chunk's name without its content hash.
const nameOf = (file) => file.replace(/-[A-Za-z0-9_-]{8}\.(js|css)$/, "");

let files;
try {
  files = readdirSync(assets);
} catch {
  console.error("No dist/assets: build the app first (pnpm --filter @ever-one/app build).");
  process.exit(1);
}

const rows = files
  .filter((f) => f.endsWith(".js") || f.endsWith(".css"))
  .map((file) => {
    const gz = kib(gzipSync(readFileSync(join(assets, file))).length);
    const name = nameOf(file);
    const limit = file.endsWith(".css")
      ? budget.css
      : file === entry
        ? budget.entry
        : (budget.chunks[name] ?? budget.page);
    return { file, name, gz, limit, over: gz > limit };
  })
  .sort((a, b) => b.gz - a.gz);

console.log("chunk".padEnd(40), "gzip KiB".padStart(9), "budget".padStart(7));
for (const r of rows.slice(0, 15)) {
  console.log(
    `${r.over ? "✗" : " "} ${r.name}${r.file === entry ? " (entry)" : ""}`.padEnd(40),
    r.gz.toFixed(1).padStart(9),
    String(r.limit).padStart(7),
  );
}
console.log(`… ${rows.length} chunks in all.`);

const over = rows.filter((r) => r.over);
if (over.length > 0) {
  console.error(
    `\n${over.length} over budget: ${over.map((r) => `${r.name} ${r.gz.toFixed(1)} KiB > ${r.limit}`).join(", ")}.`,
  );
  console.error(
    "Split the page (lazy-load what it shows later) or, when the growth is wanted, raise its line in apps/app/size-budget.json in the same change.",
  );
  process.exit(1);
}
console.log("Every chunk is within its budget.");
