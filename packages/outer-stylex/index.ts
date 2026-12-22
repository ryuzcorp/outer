// Shared StyleX integration for Outer's web apps (mirrors
// `coatx/website/blume.config.ts`: babel plugin + virtual CSS,
// `useLayers: true`). Each app passes the island dirs whose files may call
// `stylex.create()`; the integration compiles them at config load (dev
// restarts pick up new files, like the coatx sink list this mirrors) and
// serves the collected atoms as `virtual:outer-stylex.css`. Deterministic:
// every StyleX file is compiled before the virtual module is emitted, and
// the shells import that module after their own CSS — so the app atoms land
// in top-level `priority1…n` layers above the nested `coatx` layer declared
// in the shell CSS (`@layer ui-sdk, coatx;` runs first there). Every app
// rule therefore beats every coatx rule on the same element. Files that
// never import `@stylexjs/stylex` are skipped at transform time.
import { readdirSync, readFileSync } from "node:fs";
import { transformAsync } from "@babel/core";
import syntaxTypescript from "@babel/plugin-syntax-typescript";
import stylexBabelPlugin from "@stylexjs/babel-plugin";
import type { AstroIntegration } from "astro";

const VIRTUAL_STYLEX_ID = "virtual:outer-stylex.css";
const RESOLVED_VIRTUAL_STYLEX_ID = `\0${VIRTUAL_STYLEX_ID}`;

export interface OuterStylexOptions {
  // Unique integration name per app (shows up in Astro's logs).
  name: string;
  // Absolute island dirs to scan and transform, e.g. the console
  // `_islands` dir or the landing dir.
  roots: string[];
  // Project root for StyleX's `unstable_moduleResolution`.
  rootDir: string;
}

// Every island that may call `stylex.create()`, walked at config load.
function stylexFiles(roots: string[]): string[] {
  const out: string[] = [];
  const walk = (dir: string): void => {
    for (const entry of readdirSync(dir, { withFileTypes: true })) {
      const full = `${dir}/${entry.name}`;
      if (entry.isDirectory()) {
        walk(full);
      } else if (/\.[jt]sx?$/.test(entry.name)) {
        out.push(full);
      }
    }
  };
  for (const root of roots) {
    walk(root);
  }
  return out.sort();
}

interface StylexMetadata {
  stylex?: unknown[];
}

const transformStylexFile = async (
  code: string,
  filename: string,
  rootDir: string,
): Promise<{ code: string; rules: unknown[] }> => {
  const transformed = await transformAsync(code, {
    babelrc: false,
    configFile: false,
    filename,
    plugins: [
      [syntaxTypescript, { isTSX: true }],
      [
        stylexBabelPlugin,
        {
          dev: false,
          genConditionalClasses: true,
          runtimeInjection: false,
          treeshakeCompensation: true,
          unstable_moduleResolution: {
            rootDir,
            type: "commonJS",
          },
        },
      ],
    ],
  });

  const meta = transformed?.metadata as StylexMetadata | undefined;

  return {
    code: transformed?.code ?? code,
    rules: Array.isArray(meta?.stylex) ? meta.stylex : [],
  };
};

export const outerStylex = ({
  name,
  roots,
  rootDir,
}: OuterStylexOptions): AstroIntegration => ({
  name,
  hooks: {
    "astro:config:setup": ({ updateConfig }) => {
      const rulesByFile = new Map<string, unknown[]>();
      const underRoots = (id: string): boolean =>
        roots.some((root) => id === root || id.startsWith(`${root}/`));

      updateConfig({
        vite: {
          plugins: [
            {
              name: `${name}-vite`,
              enforce: "pre",
              resolveId(id) {
                if (id === VIRTUAL_STYLEX_ID) {
                  return RESOLVED_VIRTUAL_STYLEX_ID;
                }
                return undefined;
              },
              async load(id) {
                if (id !== RESOLVED_VIRTUAL_STYLEX_ID) {
                  return undefined;
                }
                for (const file of stylexFiles(roots)) {
                  if (!rulesByFile.has(file)) {
                    const source = readFileSync(file, "utf8");
                    if (!source.includes("@stylexjs/stylex")) {
                      continue;
                    }
                    const { rules } = await transformStylexFile(
                      source,
                      file,
                      rootDir,
                    );
                    rulesByFile.set(file, rules);
                  }
                }

                const allRules = stylexFiles(roots).flatMap(
                  (file) => rulesByFile.get(file) ?? [],
                );

                return allRules.length > 0
                  ? stylexBabelPlugin.processStylexRules(allRules, {
                      useLayers: true,
                    })
                  : "/* outer stylex */";
              },
              async transform(code, id) {
                const cleanId = id.split("?")[0] ?? id;

                if (
                  !underRoots(cleanId) ||
                  !/\.[jt]sx?$/.test(cleanId) ||
                  !code.includes("@stylexjs/stylex")
                ) {
                  return undefined;
                }

                const { code: nextCode, rules } = await transformStylexFile(
                  code,
                  cleanId,
                  rootDir,
                );

                rulesByFile.set(cleanId, rules);

                return { code: nextCode, map: null };
              },
            },
          ],
        },
      });
    },
  },
});
