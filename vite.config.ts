import antiSlop from "ultracite/oxlint/anti-slop";
import core from "ultracite/oxlint/core";
import ultracite from "ultracite/oxfmt";
import { defineConfig } from "vite-plus";

// Workspace root config: owns lint, fmt, staged and the task graph.
// App configs keep only what is theirs (vitest `test` blocks, framework
// settings). `vp lint` / `vp fmt` / `vp check` from the root apply these
// settings across packages; from a package dir they still use the root
// settings unless that package defines its own block (don't).
//
// Globs resolve from this file: use workspace paths (apps/website/**).
// Vite+ covers the apps, the shared packages and the root scripts. The Rust
// crates hold byte-exact test fixtures, so they and the rest stay out.
//
// Outer Studio (apps/studio, packages/areia) lints under the stricter
// Areia rules — ultracite oxlint core plus anti-slop and ilha/oxlint —
// applied through `overrides` scoped to its paths only, so the website
// and dashboard keep exactly the rules and formatting they have today.
// The studio_exec runner (apps/runner) is new code, so it follows the
// same stricter rules despite not being a workspace app.
// The plugin implementations load globally (oxlint cannot scope
// `jsPlugins` per path), but their rules switch on only inside the
// Studio override; with no rule enabled elsewhere they change nothing
// outside it. The formatter scopes the same way through oxfmt
// `overrides`: the site keeps the root defaults it has today, Studio
// paths format under ultracite oxfmt (how they arrived). `vp check`
// must leave website/dashboard files untouched.
const ignorePatterns = [
  "**/dist/**",
  "**/.astro/**",
  "**/.blume/**",
  "**/.blume-verify/**",
  "**/node_modules/**",
  "apps/website/docs/**",
  "apps/website/public/**",
  "apps/website/brand-src/**",
  "apps/dashboard/public/**",
  // Studio build output: the committed frame bundle is generated
  // (regenerate with `bun ./build-frame.ts` in packages/areia), and
  // the embedded sample (regenerate with `bun ./build-sample.ts` in
  // apps/studio); void writes its own state beside the app.
  "**/*.min.js",
  "apps/studio/sample-content.ts",
  "apps/studio/.void/**",
  "apps/studio/.wrangler/**",
  "dist/**",
  "crates/**",
  "e2e/**",
  "deploy/**",
  "docker/**",
  ".github/**",
  "*.md",
];
const { ignorePatterns: _ultraciteIgnores, ...ultraciteFmt } = ultracite;
export default defineConfig({
  fmt: {
    ignorePatterns: [...(ultracite.ignorePatterns ?? []), ...ignorePatterns],
    overrides: [
      { files: ["apps/studio/**", "packages/areia/**", "apps/runner/**"], ...ultraciteFmt },
    ],
  },
  lint: {
    ignorePatterns,
    jsPlugins: [...(antiSlop.jsPlugins ?? []), "ilha/oxlint", "coatx/oxlint"],
    overrides: [
      {
        // The console (VICE app): the template's ilha rules plus the
        // coatx rules, so islands stay atoms-clean and styling stays
        // recipes + layout. `coatx/oxlint` loads globally (oxlint cannot
        // scope `jsPlugins` per path) but its rules switch on only inside
        // this override; with no rule enabled elsewhere it changes nothing
        // outside it.
        files: ["apps/dashboard/**"],
        rules: {
          "oxlint-plugin-ilha/function-in-atom": "error",
          "oxlint-plugin-ilha/no-conditional-primitive": "error",
          "oxlint-plugin-ilha/no-instruction-outside-generator": "error",
          "oxlint-plugin-ilha/no-primitive-outside-component": "error",
          "oxlint-plugin-ilha/no-react-props": "error",
          "oxlint-plugin-ilha/require-key-in-map": "error",
          "oxlint-plugin-coatx/no-utility-classes": "error",
          "oxlint-plugin-coatx/no-hardcoded-color": "error",
          "oxlint-plugin-coatx/no-unstyled-control": "error",
          "oxlint-plugin-coatx/no-other-ui-kit": "error",
        },
      },
      {
        files: ["apps/studio/**", "packages/areia/**", "apps/runner/**"],
        rules: {
          ...antiSlop.rules,
          ...core.rules,
          "oxlint-plugin-ilha/function-in-atom": "error",
          "oxlint-plugin-ilha/no-conditional-primitive": "error",
          "oxlint-plugin-ilha/no-instruction-outside-generator": "error",
          "oxlint-plugin-ilha/no-primitive-outside-component": "error",
          "oxlint-plugin-ilha/no-react-props": "error",
          "oxlint-plugin-ilha/require-key-in-map": "error",
        },
      },
      {
        // The studio_exec runner: a Cloudflare worker validating hostile
        // socket input at its boundary. Its contract is shape checks
        // (`typeof`, single-statement guards) and exactly two isolate
        // classes (the `Bridge` entrypoint plus the `Run` object), so the
        // three rules below stay off here; everything else still applies.
        files: ["apps/runner/**"],
        rules: {
          "anti-slop/no-runtime-typeof": "off",
          "anti-slop/require-readable-spacing": "off",
          "eslint/max-classes-per-file": "off",
        },
      },
      {
        // A network simulation: it must take its steps strictly one after
        // another and draw bits from its own generator. Rewriting it to fit
        // these rules changed its schedule and made it report false failures.
        files: ["apps/studio/test/live-chaos-harness.ts"],
        rules: {
          "anti-slop/no-chained-type-assertions": "off",
          "anti-slop/no-known-value-widening": "off",
          "anti-slop/no-unknown-returns": "off",
          "anti-slop/require-safety-comment-for-type-assertion": "off",
          "eslint/complexity": "off",
          "eslint/func-style": "off",
          "eslint/no-await-in-loop": "off",
          "eslint/no-bitwise": "off",
          "eslint/no-empty-function": "off",
          "eslint/no-nested-ternary": "off",
          "eslint/prefer-named-capture-group": "off",
          "eslint/require-await": "off",
          "typescript/consistent-type-imports": "off",
          "typescript/method-signature-style": "off",
          "typescript/no-invalid-void-type": "off",
          "unicorn/no-await-expression-member": "off",
        },
      },
    ],
  },
  staged: {
    "*": "vp check --fix",
  },
  run: {
    tasks: {
      // The one output dir the Rust server serves (OUTER_SITE_DIR):
      // both apps build in parallel, then their outputs merge into
      // dist/site. No cache: the app builds are uncached, and a stale
      // dist/site must never ship to a release.
      build: {
        command: "bun ./scripts/assemble-site.mjs",
        dependsOn: ["outer-website#build", "outer-dashboard#build"],
        cache: false,
      },
      // Hand-written landing links must resolve in the assembled site
      // (Blume validate only knows Blume's own routes). Runs after build.
      // Uncached: a skipped link check is a missed broken link.
      "check:links": {
        command: "bun ./apps/website/scripts/check-landing-links.mjs ./dist/site",
        dependsOn: ["build"],
        cache: false,
      },
    },
  },
});
