import { defineHandler } from "void";

/**
 * The live project entry is a development path: without a baked-in setup
 * token it answers 404, like the provisioning route it is paired with.
 * Production builds omit both, so no stranger can open or mint projects.
 */
export const loader = defineHandler((context) => {
  // SAFETY: import.meta.env is untyped in the worker; the value is either a
  // baked-in string or undefined, and both are handled below.
  const setup = import.meta.env.VITE_STUDIO_SETUP_TOKEN as string | undefined;

  if (setup === undefined || setup === "") {
    return context.notFound();
  }

  return {};
});
