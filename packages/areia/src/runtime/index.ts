/**
 * What a project imports as `areia`. These files also ship inside exported
 * websites, so this directory imports nothing but Ilha and StyleX.
 */
export { composition, frameCount, frameTime, viewOf } from "./composition.ts";

export type { Composition, Size } from "./composition.ts";

export { Clip } from "./clip.tsx";

export type { ClipProps } from "./clip.tsx";

export { Audio } from "./audio.tsx";

export type { AudioProps } from "./audio.tsx";
