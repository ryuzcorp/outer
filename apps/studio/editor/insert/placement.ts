/** Where new things go, and what new artboards are called. */

import type { ArtboardKind } from "areia/source";
import type { Artboard } from "areia/stage";

const GAP = 80;

const KINDS = {
  image: { folder: "images", height: 1080, name: "Image", width: 1080 },
  page: { folder: "pages", height: 1024, name: "Page", width: 1440 },
  video: { folder: "videos", height: 1080, name: "Video", width: 1920 },
} as const;

interface Area {
  readonly x: number;
  readonly y: number;
  readonly width: number;
  readonly height: number;
}

/** An artboard over `spot`; closer than half a gap counts. */
const blocking = (artboards: readonly Artboard[], spot: Area): Artboard | undefined =>
  artboards.find(
    (board) =>
      spot.x < board.x + board.width + GAP / 2 &&
      spot.x + spot.width + GAP / 2 > board.x &&
      spot.y < board.y + board.height + GAP / 2 &&
      spot.y + spot.height + GAP / 2 > board.y,
  );

/** The first space right of `near` that no artboard covers. */
export const freeSpot = (
  artboards: readonly Artboard[],
  near: Artboard | null,
  { width, height }: Pick<Area, "height" | "width">,
): Pick<Area, "x" | "y"> => {
  const y = near ? near.y : 0;
  let x = near ? near.x + near.width + GAP : 0;

  for (
    let hit = blocking(artboards, { height, width, x, y });
    hit;
    hit = blocking(artboards, { height, width, x, y })
  ) {
    x = hit.x + hit.width + GAP;
  }

  return { x, y } satisfies Pick<Area, "x" | "y">;
};

export interface Identity {
  readonly name: string;
  readonly slug: string;
  readonly file: string;
}

/** An artboard's name, id and file that nothing else in the project uses. */
export const identityFor = (
  base: string,
  folder: string,
  artboards: readonly Artboard[],
  files: ReadonlyMap<string, unknown>,
): Identity => {
  const root =
    base
      .toLowerCase()
      .replaceAll(/[^a-z0-9]+/gu, "-")
      .replaceAll(/^-|-$/gu, "") || "artboard";

  for (let count = 1; ; count += 1) {
    const name = count === 1 ? base : `${base} ${String(count)}`;
    const slug = count === 1 ? root : `${root}-${String(count)}`;
    const file = `${folder}/${slug}.tsx`;

    const taken =
      files.has(file) ||
      artboards.some(
        (board) => board.id === slug || board.name === name || board.path === `/${slug}`,
      );

    if (!taken) {
      return { file, name, slug } satisfies Identity;
    }
  }
};

/** A new artboard of `kind`, placed beside `near`. */
export const newArtboard = (
  kind: ArtboardKind,
  artboards: readonly Artboard[],
  files: ReadonlyMap<string, unknown>,
  near: Artboard | null,
): Artboard => {
  const { folder, height, name, width } = KINDS[kind];
  const identity = identityFor(name, folder, artboards, files);

  const board: Artboard = {
    file: identity.file,
    height,
    id: identity.slug,
    name: identity.name,
    width,
    ...freeSpot(artboards, near, { height, width }),
  };

  if (kind === "page") {
    return { ...board, path: `/${identity.slug}` };
  }

  return kind === "video" ? { ...board, duration: 5000 } : board;
};
