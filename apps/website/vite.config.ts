import { defineConfig } from "vite-plus";

export default defineConfig({
  fmt: {
    ignorePatterns: ["dist", ".astro", ".blume-verify", "docs", "public", "brand-src"],
  },
  lint: {
    ignorePatterns: ["dist", ".astro", ".blume-verify", "docs", "public", "brand-src"],
  },
  staged: {
    "*": "vp check --fix",
  },
  test: {
    environment: "node",
    include: ["pages/**/*.test.{ts,tsx}", "scripts/**/*.test.{ts,tsx}"],
  },
});
