import { defineConfig } from "vite-plus";

export default defineConfig({
  fmt: {
    ignorePatterns: ["dist", ".astro", "public"],
  },
  lint: {
    ignorePatterns: ["dist", ".astro", "public"],
  },
  staged: {
    "*": "vp check --fix",
  },
  test: {
    environment: "node",
    include: ["src/**/*.test.{ts,tsx}"],
  },
});
