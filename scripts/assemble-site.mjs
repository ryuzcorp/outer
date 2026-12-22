// Assemble the one output dir the Rust server serves (`OUTER_SITE_DIR`,
// default `./dist/site`): the website build plus the dashboard build,
// merged without file collisions. The dashboard emits only `console/**`
// plus hashed `_astro/*` assets; every other route (docs, landing,
// sitemap, `.well-known`, 404, favicons) ships from the website. Run after
// both builds (see root `build`); refuses to silently overwrite when the
// same relative path carries different bytes.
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
const DASHBOARD = join(ROOT, "apps/dashboard/dist");
const OUT = process.argv[2] ?? join(ROOT, "dist/site");

const walk = (dir) =>
  readdirSync(dir).flatMap((entry) => {
    const full = join(dir, entry);
    return statSync(full).isDirectory() ? walk(full) : [full];
  });

const relative = (base, full) =>
  full.slice(base.length + 1);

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

let copied = 0;
let identical = 0;
for (const full of walk(DASHBOARD)) {
  const rel = relative(DASHBOARD, full);
  const dest = join(OUT, rel);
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
console.log(
  `assemble-site: ${OUT} (website + ${copied} dashboard files, ${identical} identical)`,
);
