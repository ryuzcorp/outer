declare module "@stylexjs/babel-plugin/lib/index.browser.js" {
  import type { Rule } from "@stylexjs/babel-plugin";

  const plugin: ((...args: never[]) => object) & {
    processStylexRules: (rules: Rule[], options: { readonly useLayers: boolean }) => string;
  };

  export default plugin;
}
