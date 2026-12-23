// Vitest runs without the StyleX unplugin, so the compile-time-only calls
// (`create`, `defineVars`, `createTheme`) would throw at module scope.
// Stub `create` to the identity (component render tests assert markup,
// never compiled class names) and pass `defineVars`/`createTheme` values
// through. The source-scanning style-merge test never imports the runtime,
// so it is unaffected either way.
import { vi } from "vite-plus/test";

vi.mock("@stylexjs/stylex", async (importOriginal) => {
  const actual = await importOriginal<typeof import("@stylexjs/stylex")>();
  return {
    ...actual,
    create: (styles: unknown) => styles,
    defineVars: (vars: unknown) => vars,
    createTheme: (_base: unknown, overrides: unknown) => overrides,
  };
});
