import { defineMeta } from "blume";

// The Guide tab owns the root: Outer documentation (/docs) first, then the
// below; `/` itself is the marketing landing (pages/index.astro). Groups
// order themselves via their own meta.ts. The Agents and Reference tabs
// scope their own folders.
export default defineMeta({
  pages: ["docs"],
});
