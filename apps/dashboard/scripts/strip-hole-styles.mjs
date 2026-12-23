// Strip ilha's inline hole styles from the prerendered console shells.
//
// Void's SSR serializes every component hole as `<span data-ilha-slot>`
// WITH ilha's `display: contents` inline style, but the console CSP
// blocks `style=` attributes. Rendering is carried by the
// `span[data-ilha-slot]` rule in `pages/app.css` (covered by `style-src
// 'self'`), and hydration matches holes on the `data-ilha-slot` attribute
// alone — so dropping the attribute changes nothing but the CSP errors.
// Exit behavior (mirrored below): exit non-zero when a shell still carries
// a hole style after stripping (the serializer changed — look before
// relaxing); warn, but still succeed, when nothing was stripped.
import { readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";

const ROOT = join(import.meta.dirname, "..");
const FILES = ["dist/client/console.html", "dist/client/console/app.html"];
const NEEDLE = ' style="display:contents"';

let stripped = 0;
for (const file of FILES) {
  const path = join(ROOT, file);
  let html;
  try {
    html = readFileSync(path, "utf8");
  } catch {
    console.error(`strip-hole-styles: missing shell ${file}`);
    process.exit(1);
  }
  const count = html.split(NEEDLE).length - 1;
  if (count > 0) {
    writeFileSync(path, html.split(NEEDLE).join(""));
  }
  stripped += count;
  if (/data-ilha-slot="\d+" style="/.test(html.split(NEEDLE).join(""))) {
    console.error(`strip-hole-styles: ${file} still carries a hole style`);
    process.exit(1);
  }
}
if (stripped === 0) {
  console.warn("strip-hole-styles: stripped nothing (serializer changed?)");
} else {
  console.log(`strip-hole-styles: stripped ${stripped} hole styles`);
}
