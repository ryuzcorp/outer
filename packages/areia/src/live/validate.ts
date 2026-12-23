import { availablePlugins, availablePresets, transform } from "@babel/standalone";

import { LiveError } from "./error.ts";
import { parseManifest } from "./manifest.ts";

/**
 * Babel already compiles every project (StyleX runs on its browser build),
 * and unlike the native parser it runs unchanged in Node, browsers and
 * workers. The live room validates with it so one parser refuses everywhere.
 */
const checkSyntax = (file: string, text: string): void => {
  try {
    transform(text, {
      ast: false,
      babelrc: false,
      code: false,
      configFile: false,
      filename: file,
      plugins: [availablePlugins["syntax-jsx"]],
      presets: [[availablePresets.typescript, {}]],
      sourceType: "module",
    });
  } catch (error) {
    if (error instanceof Error) {
      // SAFETY: Babel attaches { line, column } to the syntax errors it throws.
      const { loc } = error as Error & {
        loc?: { column?: number; line?: number };
      };

      const [first] = error.message.split("\n");

      throw new LiveError(
        "LIVE_PARSE",
        `${file}:${loc?.line ?? 1}:${(loc?.column ?? 0) + 1} ${(first ?? "does not parse").replace(/^\/[^:]*: /u, "")}`,
      );
    }

    throw new LiveError("LIVE_PARSE", `${file}: ${String(error)}`);
  }
};

/**
 * Refuse text that leaves an artboard unparseable, naming the file and the
 * line. The caller keeps the project as it was.
 */
export const checkArtboard = (file: string, text: string): void => {
  if (!file.endsWith(".tsx")) {
    return;
  }

  checkSyntax(file, text);
};

/** Refuse a `studio.json` replacement that does not parse, with its reason. */
export const checkManifestFile = (text: string): void => {
  parseManifest(text);
};
