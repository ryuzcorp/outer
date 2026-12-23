// `/console/app` document head: page title + description over the
// shared head in `void.config.ts`, plus the hashed theme classes.
import { defineHead } from "void";

import { consoleHtmlAttrs } from "./_head.ts";

export const head = defineHead(() => ({
  title: "App · Outer console",
  meta: [{ name: "description", content: "One Outer app: status, metrics and agent activity." }],
  htmlAttrs: consoleHtmlAttrs(),
}));
