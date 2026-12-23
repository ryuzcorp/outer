import { defineConfig } from "vite-plus";

export default defineConfig({
  test: { hookTimeout: 60_000, testTimeout: 30_000 },
});
