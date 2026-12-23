import * as stylex from "@stylexjs/stylex";
import * as ilha from "ilha";
import * as jsxRuntime from "ilha/jsx-runtime";
import type { Component } from "ilha/renderer";

/* oxlint-disable anti-slop/no-runtime-typeof -- the module loader boundary: a freshly evaluated file default-exports either a component function or a composition object, and only a runtime shape check tells them apart. */
import type { Composition } from "../runtime/composition.ts";
import { AreiaError } from "../runtime/error.ts";
import type { CompiledProject } from "./index.ts";

interface ProjectModule {
  readonly default?: Composition | string;
}

type Module = ProjectModule | typeof ilha | typeof jsxRuntime | typeof stylex;

/** What one project module loads as: a component, or a composition. */
export type StudioEntry = Composition | Component;

/**
 * Run one compiled module and return its default export, component or
 * composition. `assets` maps each imported file to a URL.
 */
export const runEntry = (
  { entry, modules }: Pick<CompiledProject, "entry" | "modules">,
  assets: ReadonlyMap<string, string>,
): StudioEntry => {
  const loaded = new Map<string, Module>([
    ["@stylexjs/stylex", stylex],
    ["ilha", ilha],
    ["ilha/jsx-runtime", jsxRuntime],
    ...[...assets].map(([path, url]) => [path, { __esModule: true, default: url }] as const),
  ]);

  const load = (path: string): Module => {
    const done = loaded.get(path);

    if (done) {
      return done;
    }

    const exports: ProjectModule = {};
    // Registered before it runs, so import cycles see the partial module.
    loaded.set(path, exports);

    // oxlint-disable-next-line no-new-func -- running the user's own code is the point.
    const run = new Function(
      "require",
      "exports",
      `${modules.get(path) ?? ""}\n//# sourceURL=areia:///${path}`,
    );

    run(load, exports);

    return exports;
  };

  // SAFETY: checked right below; either a component or a composition.
  const { default: exported } = load(entry) as { default?: StudioEntry };

  if (typeof exported !== "function" && typeof exported?.view !== "function") {
    throw new AreiaError(
      "COMPOSITION_INVALID",
      `${entry} must default-export a component or composition({ ... })`,
    );
  }

  return exported;
};

/**
 * Run a compiled project in this page and return its composition. `assets`
 * maps each imported file to a URL.
 */
export const runProject = (
  { entry, modules }: Pick<CompiledProject, "entry" | "modules">,
  assets: ReadonlyMap<string, string>,
): Composition => {
  const exported = runEntry({ entry, modules }, assets);

  // SAFETY: checked right below; a composition is what `composition()` returns.
  if (typeof exported === "function") {
    throw new AreiaError(
      "COMPOSITION_INVALID",
      `${entry} must default-export composition({ ... })`,
    );
  }

  return exported;
};
