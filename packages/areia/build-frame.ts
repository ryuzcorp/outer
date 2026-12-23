/**
 * Bundle the sandboxed frame runtime to one classic script.
 *
 * The editor's artboard iframes run on an opaque origin, where module
 * scripts would need CORS. A classic script needs none, so the frame loads
 * `public/areia-frame.js` by URL from its srcdoc page. Run after changing
 * anything under `src/stage` that the frame imports, and commit the result.
 */
import path from "node:path";

const root = import.meta.dirname;

// The committed bundle lives in the studio app's public dir; the
// reproducibility check (`bun ./check-frame-bundle.ts`) points this at a
// scratch dir through `FRAME_OUTDIR` and diffs the result.
const outdir =
  process.env["FRAME_OUTDIR"] ?? path.join(root, "..", "..", "apps", "studio", "public");

const result = await Bun.build({
  banner: "/* oxlint-disable -- generated, do not edit. Regenerate with `bun build-frame.ts`. */",
  entrypoints: [path.join(root, "src/stage/frame-entry.ts")],
  format: "iife",
  minify: true,
  naming: "areia-frame.min.js",
  outdir,
  target: "browser",
});

if (!result.success) {
  for (const message of result.logs) {
    console.error(message);
  }

  process.exit(1);
}

console.log("frame bundle written");
