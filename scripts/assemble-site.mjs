// Assemble the one output dir the Rust server serves (`OUTER_SITE_DIR`,
// default `./dist/site`): the website build plus the dashboard build,
// merged without file collisions. The dashboard contributes only what the
// console needs — `console.html`, `console/app.html` and hashed
// `_console/*` assets — everything else in its `dist/client/` (the
// `.vite` manifest, `_void` page data, the Cloudflare `_headers` file,
// its own `404.html`) stays out: the site 404, favicons and every other
// route ship from the website, and the console fetches no `_void` page
// data (it navigates by URL query, never through the Void router). Run
// after both builds (see root `build`); refuses to silently overwrite
// when the same relative path carries different bytes.
import {
  cpSync,
  existsSync,
  mkdirSync,
  readdirSync,
  readFileSync,
  rmSync,
  statSync,
} from "node:fs";
import { join } from "node:path";

const ROOT = join(import.meta.dirname, "..");
const WEBSITE = join(ROOT, "apps/website/dist");
const DASHBOARD = join(ROOT, "apps/dashboard/dist/client");
const OUT = process.argv[2] ?? join(ROOT, "dist/site");

// The dashboard files the console serves. `console.html` answers
// `/console`, `console/app.html` answers `/console/app`; `_console/`
// holds every hashed asset both shells reference.
const DASHBOARD_FILES = ["console.html", join("console", "app.html")];

const walk = (dir) =>
  readdirSync(dir).flatMap((entry) => {
    const full = join(dir, entry);
    return statSync(full).isDirectory() ? walk(full) : [full];
  });

const relative = (base, full) => full.slice(base.length + 1);

if (!existsSync(WEBSITE)) {
  console.error(`assemble-site: no website build at ${WEBSITE}`);
  process.exit(1);
}
if (!existsSync(DASHBOARD)) {
  console.error(`assemble-site: no dashboard build at ${DASHBOARD}`);
  process.exit(1);
}

rmSync(OUT, { recursive: true, force: true });
mkdirSync(OUT, { recursive: true });
cpSync(WEBSITE, OUT, { recursive: true });

const dashboardFiles = [
  ...DASHBOARD_FILES,
  ...walk(join(DASHBOARD, "_console")).map((full) => relative(DASHBOARD, full)),
];

let copied = 0;
let identical = 0;
for (const rel of dashboardFiles) {
  const full = join(DASHBOARD, rel);
  const dest = join(OUT, rel);
  if (!existsSync(full)) {
    console.error(`assemble-site: dashboard file missing: ${rel}`);
    process.exit(1);
  }
  if (!existsSync(dest)) {
    mkdirSync(join(dest, ".."), { recursive: true });
    cpSync(full, dest);
    copied++;
    continue;
  }
  const next = readFileSync(full);
  const prev = readFileSync(dest);
  if (next.equals(prev)) {
    identical++;
    continue;
  }
  console.error(`assemble-site: collision with different bytes: ${rel}`);
  process.exit(1);
}
console.log(`assemble-site: ${OUT} (website + ${copied} dashboard files, ${identical} identical)`);
