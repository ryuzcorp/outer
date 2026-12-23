// `/console` document head: page title + description over the shared
// head in `void.config.ts`, plus the hashed theme classes on `<html>`.
import { defineHead } from "void";

import { consoleHtmlAttrs } from "./_head.ts";

export const head = defineHead(() => ({
  title: "Console · Outer",
  meta: [{ name: "description", content: "Your Outer apps: status, metrics and agent activity." }],
  htmlAttrs: consoleHtmlAttrs(),
}));
