import { theme } from "coatx/themes.stylex";

/**
 * The document classes behind the dark theme. Referenced here so the
 * theme CSS ships with any bundle that imports this module.
 */
export const darkClasses = theme("dark").split(" ");

const darkAdds = darkClasses
  .map((name) => `document.documentElement.classList.add("${name}")`)
  .join(";");

/**
 * The theme before anything paints: `?theme=` wins, then the last choice
 * the toggle stored, then the system setting. Shared by the app shell
 * (void.config.ts) and the plain server pages (server/signin.ts).
 */
export const firstPaintTheme = `(function(){try{var param=new URLSearchParams(location.search).get("theme");var stored=null;try{stored=localStorage.getItem("studio.theme");}catch(error){}var mode=param==="dark"||param==="light"?param:(stored==="dark"||(stored!=="light"&&matchMedia("(prefers-color-scheme: dark)").matches))?"dark":"light";if(mode==="dark"){${darkAdds};document.documentElement.style.colorScheme="dark";document.documentElement.style.backgroundColor="#09090b";}else{document.documentElement.style.colorScheme="light";document.documentElement.style.backgroundColor="#ffffff";}}catch(error){}})();`;
