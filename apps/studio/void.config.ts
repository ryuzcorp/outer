import { theme } from "coatx/themes.stylex";
import { defineConfig } from "void/config";

import brand from "./brand.json";

// The StyleX classes behind the dark theme, for the first-paint script
// below. Referencing the theme here also keeps its CSS in the bundle.
const darkClasses = theme("dark").split(" ");

const darkAdds = darkClasses
  .map((name) => `document.documentElement.classList.add("${name}")`)
  .join(";");

/**
 * The theme before the editor boots: `?theme=` wins, then the last choice
 * the toggle stored, then the system setting. The editor run-time keeps
 * the document on the same mode from here on.
 */
const firstPaintTheme = `(function(){try{var param=new URLSearchParams(location.search).get("theme");var stored=null;try{stored=localStorage.getItem("studio.theme");}catch(error){}var mode=param==="dark"||param==="light"?param:(stored==="dark"||(stored!=="light"&&matchMedia("(prefers-color-scheme: dark)").matches))?"dark":"light";if(mode==="dark"){${darkAdds};document.documentElement.style.colorScheme="dark";document.documentElement.style.backgroundColor="#09090b";}else{document.documentElement.style.colorScheme="light";document.documentElement.style.backgroundColor="#ffffff";}}catch(error){}})();`;

export default defineConfig({
  cloudflare: { name: "areia-editor" },
  head: {
    htmlAttrs: { lang: "en" },
    link: [{ href: "/favicon.svg", rel: "icon", type: "image/svg+xml" }],
    meta: [
      { charset: "utf-8" },
      { content: "width=device-width, initial-scale=1", name: "viewport" },
      { content: brand.description, name: "description" },
    ],
    script: [{ innerHTML: firstPaintTheme }],
    title: brand.name,
  },
  worker: { compatibility_date: "2026-09-01" },
});
