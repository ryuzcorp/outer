// No same-property StyleX merges on one element.
//
// App StyleX atoms all land in the same top-level cascade layers, so when
// two separately resolved class strings (two `x()` calls, or `x()` plus a
// helper that calls `x()`) set the same CSS property on one element, the
// winner is decided by generated-class-name sort order — not by call
// order — and silently flips whenever a file moves (class names hash the
// package-relative path). The fix is one `x(a, b)` call per element
// (last wins, deterministically). Gluing an app class onto a coatx recipe
// class is fine: recipes live in the nested `coatx` layer, below the app
// layer, by design.
//
// This test parses the island sources (no build needed): it maps every
// `stylex.create` key to its static CSS properties, resolves `x()` args
// and `x()`-based helpers, and reports every class template that lands
// two app-layer resolutions setting the same property. It names the file,
// line and property.
import { readdirSync, readFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { describe, expect, it } from "vite-plus/test";

const HERE = dirname(new URL(import.meta.url).pathname);

// External style sources: recipes and themes from these packages live in
// other cascade layers (nested `coatx`, ui-sdk base), so gluing them next
// to an app class can never flip an app property. Only relative imports
// resolve to app code below.
const EXTERNAL_SOURCE = /^(coatx\/|@ilha\/|@ui-sdk\/|ilha$|lucide$|simple-icons$)/;

interface Scan {
  file: string;
  code: string;
}

// All island sources.
function sources(): Scan[] {
  const out: Scan[] = [];
  const walk = (dir: string): void => {
    for (const entry of readdirSync(dir, { withFileTypes: true })) {
      const full = join(dir, entry.name);
      if (entry.isDirectory()) {
        walk(full);
      } else if (/\.[jt]sx?$/.test(entry.name)) {
        out.push({ file: full, code: readFileSync(full, "utf8") });
      }
    }
  };
  walk(HERE);
  return out.sort((a, b) => (a.file < b.file ? -1 : 1));
}

// Skip strings, template literals (with nesting), and comments, calling
// `at(i, closer)` for every other char. Returns the index after the
// matching closer for `{`, or -1.
function scanBalanced(code: string, open: number, at: (i: number, closer: string) => void): number {
  let i = open + 1;
  let depth = 1;
  while (i < code.length && depth > 0) {
    const c = code[i] ?? "";
    if (c === "`") {
      i = skipTemplate(code, i);
      continue;
    }
    if (c === '"' || c === "'") {
      i = skipString(code, i);
      continue;
    }
    if (c === "/" && code[i + 1] === "/") {
      const nl = code.indexOf("\n", i);
      i = nl === -1 ? code.length : nl + 1;
      continue;
    }
    if (c === "/" && code[i + 1] === "*") {
      const end = code.indexOf("*/", i + 2);
      i = end === -1 ? code.length : end + 2;
      continue;
    }
    if (c === "{") depth++;
    else if (c === "}") depth--;
    if (depth > 0) at(i, c);
    i++;
  }
  return depth === 0 ? i : -1;
}

function skipString(code: string, i: number): number {
  const q = code[i] ?? "";
  i++;
  while (i < code.length) {
    if (code[i] === "\\") {
      i += 2;
      continue;
    }
    if (code[i] === q) return i + 1;
    i++;
  }
  return i;
}

// A template literal starting at the backtick; handles `${}` nesting.
function skipTemplate(code: string, i: number): number {
  i++;
  while (i < code.length) {
    const c = code[i] ?? "";
    if (c === "\\") {
      i += 2;
      continue;
    }
    if (c === "`") return i + 1;
    if (c === "$" && code[i + 1] === "{") {
      const end = scanBalanced(code, i + 1, () => {});
      i = end === -1 ? code.length : end;
      continue;
    }
    i++;
  }
  return i;
}

// `obj.key` references inside an expression (ignores strings/templates).
function styleRefs(expr: string): string[] {
  const refs: string[] = [];
  let i = 0;
  const code = expr;
  const at = (j: number): void => {
    if (/[\w$]/.test(code[j - 1] ?? "")) return;
    const m = /^[A-Za-z_$][\w$]*\.[A-Za-z_$][\w$]*/.exec(code.slice(j));
    if (m) refs.push(m[0]);
  };
  while (i < code.length) {
    const c = code[i] ?? "";
    if (c === "`") {
      i = skipTemplate(code, i);
      continue;
    }
    if (c === '"' || c === "'") {
      i = skipString(code, i);
      continue;
    }
    if (c === "/" && code[i + 1] === "/") {
      const nl = code.indexOf("\n", i);
      i = nl === -1 ? code.length : nl + 1;
      continue;
    }
    if (c === "/" && code[i + 1] === "*") {
      const end = code.indexOf("*/", i + 2);
      i = end === -1 ? code.length : end + 2;
      continue;
    }
    at(i);
    i++;
  }
  return refs;
}

// Call names `ident(` in an expression (ignores method calls `a.b(`).
function callNames(expr: string): string[] {
  const names: string[] = [];
  let i = 0;
  while (i < expr.length) {
    const c = expr[i] ?? "";
    if (c === "`") {
      i = skipTemplate(expr, i);
      continue;
    }
    if (c === '"' || c === "'") {
      i = skipString(expr, i);
      continue;
    }
    const m = /(^|[^\w$.])([A-Za-z_$][\w$]*)\(/.exec(expr.slice(i));
    if (!m || m[2] === undefined) break;
    names.push(m[2]);
    i += (m.index ?? 0) + m[0].length;
  }
  return names;
}

// Map `stylex.create` const name -> key -> static CSS properties, per file.
// Only depth-1 plain properties count (conditional `@media`/`:hover`
// blocks apply under different conditions; the base layer order is what
// flips). Keys whose value cannot be parsed are absent (unknown).
function createMaps(code: string): Map<string, Map<string, Set<string>>> {
  const out = new Map<string, Map<string, Set<string>>>();
  const re = /(\w+)\s*=\s*stylex\.create\(\{/g;
  let m: RegExpExecArray | null;
  while ((m = re.exec(code)) !== null) {
    const name = m[1] ?? "";
    const open = code.indexOf("{", (m.index ?? 0) + m[0].length - 1);
    const keys = new Map<string, Set<string>>();
    scanBalanced(code, open, () => {});
    const props = new Map<string, string[]>();
    // Inside `stylex.create({`: each depth-1 key is an entry (including a
    // top-level `@media` block); every plain key nested inside it is one
    // of its CSS properties, whatever conditions guard it. Merging into
    // one `x()` call stays correct under all of them, and the layer order
    // that decides a split resolution does not care about conditions.
    let i = open + 1;
    let depth = 1;
    let entryKey = "";
    let entryProps: string[] = [];
    let inEntry = false;
    const flush = (): void => {
      if (inEntry && entryKey) props.set(entryKey, entryProps);
      inEntry = false;
      entryKey = "";
      entryProps = [];
    };
    while (i < code.length && depth > 0) {
      const c = code[i] ?? "";
      if (c === "`") {
        i = skipTemplate(code, i);
        continue;
      }
      if (c === '"' || c === "'") {
        i = skipString(code, i);
        continue;
      }
      if (c === "/" && code[i + 1] === "/") {
        const nl = code.indexOf("\n", i);
        i = nl === -1 ? code.length : nl + 1;
        continue;
      }
      if (c === "/" && code[i + 1] === "*") {
        const end = code.indexOf("*/", i + 2);
        i = end === -1 ? code.length : end + 2;
        continue;
      }
      if (c === "{") {
        depth++;
        i++;
        continue;
      }
      if (c === "}") {
        depth--;
        if (depth === 1) flush();
        i++;
        continue;
      }
      if (c === "," && depth === 1) {
        flush();
        i++;
        continue;
      }
      // Keys start at a word boundary: the char before cannot be a word
      // char or the match is a mid-word suffix (`osition` in `position`).
      const atWord = !/[\w$]/.test(code[i - 1] ?? "");
      if (atWord && depth === 1 && !inEntry) {
        const km = /^["']?([^"'\s][^"':]*?)["']?\s*:/.exec(code.slice(i));
        if (km?.[1]) {
          inEntry = true;
          entryKey = km[1];
          i += km[0].length;
          continue;
        }
      }
      if (atWord && depth >= 2 && inEntry) {
        const pm = /^["']?([A-Za-z_$][\w$-]*)["']?\s*:/.exec(code.slice(i));
        if (pm?.[1] && !/^[@:[$]/.test(pm[1])) entryProps.push(pm[1]);
      }
      i++;
    }
    flush();
    for (const [k, v] of props) keys.set(k, new Set(v));
    out.set(name, keys);
  }
  return out;
}

// `import { a, b } from "path"` per file: ident -> raw import path.
function importMap(code: string): Map<string, string> {
  const out = new Map<string, string>();
  const re = /import\s*\{([^}]*)\}\s*from\s*["']([^"']+)["']/g;
  let m: RegExpExecArray | null;
  while ((m = re.exec(code)) !== null) {
    const path = m[2] ?? "";
    for (const part of (m[1] ?? "").split(",")) {
      const name = part
        .trim()
        .split(/\s+as\s+/)
        .pop()
        ?.trim();
      if (name) out.set(name, path);
    }
  }
  return out;
}

// Resolve a relative import path to an absolute file.
function resolveImport(fromFile: string, path: string): string | null {
  if (!path.startsWith(".")) return null;
  const base = resolve(dirname(fromFile), path);
  for (const cand of [base, `${base}.ts`, `${base}.tsx`, `${base}/index.ts`]) {
    try {
      readFileSync(cand, "utf8");
      return cand;
    } catch {
      continue;
    }
  }
  return null;
}

const GLOBALS: Record<string, true> = {
  String: true,
  Number: true,
  Boolean: true,
  JSON: true,
  Math: true,
  Object: true,
  Array: true,
  encodeURIComponent: true,
  decodeURIComponent: true,
  parseInt: true,
  parseFloat: true,
  isNaN: true,
};

// Does `name` (called in `inFile`) return StyleX class strings? True for
// helpers that resolve through `x()`; false for state/data calls (their
// presence in a class template is irrelevant) and for anything unknown
// from an external package. Unknown locals are read: a body without `x(`
// cannot produce app classes.
function returnsStyles(
  name: string,
  inFile: string,
  files: Map<string, string>,
  helpers: Set<string>,
  allImports: Map<string, Map<string, string>>,
): boolean {
  if (GLOBALS[name]) return false;
  if (helpers.has(`${inFile}::${name}`)) return true;
  let code = files.get(inFile) ?? "";
  let from = allImports.get(inFile)?.get(name) ?? "";
  if (from && !from.startsWith(".")) return false;
  if (from.startsWith(".")) {
    const target = resolveImport(inFile, from);
    if (!target) return false;
    code = files.get(target) ?? "";
    if (!code) return false;
  }
  const fnBody = (src: string, n: string): string | null => {
    const decl = new RegExp(
      `(?:function\\s+${n}\\s*\\(|(?:const|let)\\s+${n}\\s*=\\s*(?:\\([^)]*\\)|[A-Za-z_$][\\w$]*)\\s*=>)`,
    ).exec(src);
    if (!decl || decl.index === undefined) return null;
    const open = src.indexOf("{", decl.index + decl[0].length - 1);
    if (open === -1) return null;
    const end = scanBalanced(src, open, () => {});
    return end === -1 ? null : src.slice(open, end);
  };
  const body = fnBody(code, name);
  if (body === null) return false;
  return /\bx\s*\(|\.attrs\s*\(|stylex\./.test(body);
}

interface Violation {
  text: string;
}

function analyze(files: Scan[]): Violation[] {
  const maps = new Map<string, Map<string, Map<string, Set<string>>>>();
  const imports = new Map<string, Map<string, string>>();
  const codes = new Map<string, string>();
  for (const f of files) {
    maps.set(f.file, createMaps(f.code));
    imports.set(f.file, importMap(f.code));
    codes.set(f.file, f.code);
  }
  // propsOf("shell.dot" in file) -> static props, or null when unknown.
  const propsOf = (ref: string, inFile: string): Set<string> | null => {
    const dot = ref.indexOf(".");
    const obj = ref.slice(0, dot);
    const key = ref.slice(dot + 1);
    const local = maps.get(inFile)?.get(obj);
    if (local?.has(key)) return local.get(key) ?? null;
    const from = imports.get(inFile)?.get(obj) ?? "";
    if (!from || EXTERNAL_SOURCE.test(from)) return null;
    const target = resolveImport(inFile, from);
    if (!target) return null;
    const tm = maps.get(target);
    if (!tm) return null;
    for (const keys of tm.values()) {
      if (keys.has(key)) return keys.get(key) ?? null;
    }
    return null;
  };

  // Helpers whose returns resolve through `x()`: name -> file -> prop sets.
  const helpers = new Map<string, { file: string; props: Set<string>[] }>();
  for (const f of files) {
    const re = /return\s+x\(([^;]*)\);/g;
    let m: RegExpExecArray | null;
    while ((m = re.exec(f.code)) !== null) {
      const before = f.code.slice(0, m.index ?? 0);
      const fn =
        [...before.matchAll(/function\s+([A-Za-z_$][\w$]*)\s*\(/g)].pop()?.[1] ??
        [...before.matchAll(/const\s+([A-Za-z_$][\w$]*)\s*=/g)].pop()?.[1] ??
        "";
      if (!fn) continue;
      const sets: Set<string>[] = [];
      for (const ref of styleRefs(m[1] ?? "")) {
        const p = propsOf(ref, f.file);
        if (p) sets.push(p);
      }
      const prev = helpers.get(`${f.file}::${fn}`);
      helpers.set(`${f.file}::${fn}`, {
        file: f.file,
        props: [...(prev?.props ?? []), ...sets],
      });
    }
  }

  const violations: Violation[] = [];
  for (const f of files) {
    // Every `class={`...`}` template: brace-match from the `{`.
    let i = 0;
    while (i < f.code.length) {
      const at = f.code.indexOf("class={", i);
      if (at === -1) break;
      const open = at + "class=".length;
      const end = scanBalanced(f.code, open, () => {});
      if (end === -1) break;
      const line = f.code.slice(0, at).split("\n").length;
      const inner = f.code.slice(open + 1, end - 1).trim();
      if (inner.startsWith("`")) {
        // Every `${...}` interpolation, including ones inside nested
        // templates (conditional `cond ? ` ${x(a)}` : ""` branches still
        // land on the element when the condition holds).
        const parts: string[] = [];
        const gather = (tpl: string): void => {
          let j = 0;
          while (j < tpl.length) {
            if (tpl[j] === "$" && tpl[j + 1] === "{") {
              const close = scanBalanced(tpl, j + 1, () => {});
              if (close === -1) break;
              const part = tpl.slice(j + 2, close - 1);
              parts.push(part);
              // Recurse into nested templates inside this interpolation.
              let k = 0;
              while (k < part.length) {
                if (part[k] === "`") {
                  const stop = skipTemplate(part, k);
                  gather(part.slice(k + 1, stop - 1));
                  k = stop;
                } else if (part[k] === "\\") {
                  k += 2;
                } else {
                  k++;
                }
              }
              j = close;
            } else if (tpl[j] === "\\") {
              j += 2;
            } else {
              j++;
            }
          }
        };
        gather(inner);
        // Each interpolation: one or more app-layer resolutions. Nested
        // templates are stripped here: the recursion above already
        // collected their interpolations as separate parts, and leaving
        // them in would let the scanners below see calls without their
        // arguments (or bare `a.b` data paths like `r.app`).
        const stripNested = (part: string): string => {
          let out = "";
          let k = 0;
          while (k < part.length) {
            if (part[k] === "`") {
              k = skipTemplate(part, k);
            } else if (part[k] === "\\") {
              out += part.slice(k, k + 2);
              k += 2;
            } else {
              out += part[k];
              k++;
            }
          }
          return out;
        };
        interface Res {
          label: string;
          props: Set<string>;
        }
        const ress: Res[] = [];
        let unknown = false;
        // Style-object idents: local `stylex.create` consts plus imports
        // that resolve to a file containing one. Bare `a.b` refs on
        // anything else are data (component props, state), not styles.
        const styleIdents = new Set<string>();
        for (const [name] of maps.get(f.file) ?? []) styleIdents.add(name);
        for (const [ident, path] of imports.get(f.file) ?? []) {
          if (EXTERNAL_SOURCE.test(path)) continue;
          const target = resolveImport(f.file, path);
          if (target && (maps.get(target)?.size ?? 0) > 0) styleIdents.add(ident);
        }
        for (const rawPart of parts) {
          const part = stripNested(rawPart);
          const calls = callNames(part);
          for (const c of calls) {
            if (c === "x" || c === "attrs") {
              const sets: Set<string>[] = [];
              let ok = true;
              for (const ref of styleRefs(part)) {
                const p = propsOf(ref, f.file);
                if (!p) {
                  ok = false;
                  break;
                }
                sets.push(p);
              }
              if (!ok) {
                unknown = true;
                break;
              }
              ress.push({
                label: `x(${styleRefs(part).join(", ")})`,
                props: new Set(sets.flatMap((s) => [...s])),
              });
            } else {
              const h = helpers.get(`${f.file}::${c}`);
              if (h) {
                ress.push({
                  label: `${c}()`,
                  props: new Set(h.props.flatMap((s) => [...s])),
                });
              } else if (returnsStyles(c, f.file, codes, new Set(helpers.keys()), imports)) {
                unknown = true;
                break;
              }
              // Anything else (recipes, state, globals) cannot move an
              // app property: ignore.
            }
          }
          if (unknown) break;
          // Bare `obj.key` strings (pre-resolved elsewhere): resolve too.
          // Only style objects count; `a.slug`/`r.app` data paths are not
          // styles and neither are recipe namespaces (handled by call).
          if (calls.length === 0) {
            for (const ref of styleRefs(part)) {
              if (!/^[A-Za-z_$][\w$]*\.[A-Za-z_$][\w$]*$/.test(ref)) continue;
              if (!styleIdents.has(ref.slice(0, ref.indexOf(".")))) continue;
              const p = propsOf(ref, f.file);
              if (!p) {
                unknown = true;
                break;
              }
              ress.push({ label: ref, props: p });
            }
          }
          if (unknown) break;
        }
        if (!unknown) {
          for (let a = 0; a < ress.length; a++) {
            for (let b = a + 1; b < ress.length; b++) {
              const A = ress[a];
              const B = ress[b];
              if (!A || !B) continue;
              for (const p of A.props) {
                if (B.props.has(p)) {
                  const rel = f.file.replace(`${HERE}/`, "");
                  violations.push({
                    text: `${rel}:${line}: ${p} from ${A.label} and ${B.label}`,
                  });
                }
              }
            }
          }
        }
      }
      i = end;
    }
  }
  return violations.sort((a, b) => (a.text < b.text ? -1 : 1));
}

describe("console style merges", () => {
  it("lands at most one app StyleX resolution per property on an element", () => {
    const all = sources();
    const violations = analyze(all);
    expect(
      violations.map((v) => v.text).join("\n"),
      "merge same-property app styles in one x(a, b) call (last wins)",
    ).toBe("");
  });
});
