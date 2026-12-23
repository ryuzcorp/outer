/**
 * Prove `apps/studio/public/areia-frame.min.js` is reproducible from
 * source: rebuild the frame bundle into a scratch dir and byte-compare it
 * with the committed file. Run after changing anything under `src/stage`
 * that the frame imports; a mismatch means the bundle was not recommitted
 * (`bun ./build-frame.ts` from this directory rewrites it).
 *
 * Run: `bun ./check-frame-bundle.ts` from `packages/areia`.
 */
import { mkdtemp, readFile, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import path from "node:path";

const root = import.meta.dirname;

const committed = path.join(root, "..", "..", "apps", "studio", "public", "areia-frame.min.js");

const scratch = await mkdtemp(path.join(tmpdir(), "areia-frame-"));

try {
  const build = Bun.spawnSync(["bun", "./build-frame.ts"], {
    cwd: root,
    env: { ...process.env, FRAME_OUTDIR: scratch },
  });

  if (!build.success) {
    console.error(build.stderr.toString());

    throw new Error("frame rebuild failed");
  }

  const [fresh, pinned] = await Promise.all([
    readFile(path.join(scratch, "areia-frame.min.js")),
    readFile(committed),
  ]);

  if (!fresh.equals(pinned)) {
    throw new Error(
      "areia-frame.min.js differs from a fresh build: run `bun ./build-frame.ts` in packages/areia and commit the result",
    );
  }

  console.log("frame bundle matches a fresh build");
} finally {
  await rm(scratch, { force: true, recursive: true });
}
