/** The source of a new artboard: a component that fills its size. */

export type ArtboardKind = "image" | "page" | "video";

/** JSX folds these into markup; written as entities they stay text. */
const escapeText = (text: string): string =>
  text.replaceAll(/[&<>{}]/gu, (character) => `&#${character.codePointAt(0)};`);

/** `Summer sale` becomes `SummerSale`; a name with no letters, `Artboard`. */
const componentName = (name: string): string => {
  const joined = (name.normalize("NFKD").match(/[A-Za-z0-9]+/gu) ?? [])
    .map((word) => word.charAt(0).toUpperCase() + word.slice(1))
    .join("");

  if (joined === "") {
    return "Artboard";
  }

  // `Clip` is imported into videos, and a name cannot start with a digit.
  return /^\d/u.test(joined) || joined === "Clip" ? `Artboard${joined}` : joined;
};

const ROOT = {
  image: `    alignItems: "center",
    backgroundColor: "#4f46e5",
    boxSizing: "border-box",
    color: "#ffffff",
    display: "flex",
    flexDirection: "column",
    fontFamily: "system-ui, sans-serif",
    height: "100vh",
    justifyContent: "center",
    overflow: "hidden",
    padding: 80,
    textAlign: "center",`,
  page: `    backgroundColor: "#ffffff",
    boxSizing: "border-box",
    color: "#0f172a",
    fontFamily: "system-ui, sans-serif",
    minHeight: "100vh",
    padding: 64,`,
  video: `    backgroundColor: "#0f172a",
    boxSizing: "border-box",
    color: "#ffffff",
    display: "flex",
    flexDirection: "column",
    fontFamily: "system-ui, sans-serif",
    height: "100vh",
    justifyContent: "center",
    overflow: "hidden",
    padding: 120,`,
} satisfies Record<ArtboardKind, string>;

const TITLE = {
  image: `    fontSize: 72,
    fontWeight: 800,
    letterSpacing: -1,
    lineHeight: 1.1,
    margin: 0,`,
  page: `    fontSize: 48,
    fontWeight: 800,
    letterSpacing: -1,
    lineHeight: 1.1,
    margin: "0 0 16px",`,
  video: `    animationDuration: "0.8s",
    animationFillMode: "both",
    animationName: rise,
    animationTimingFunction: "ease-out",
    fontSize: 96,
    fontWeight: 800,
    lineHeight: 1.1,
    margin: 0,`,
} satisfies Record<ArtboardKind, string>;

const RISE = `const rise = stylex.keyframes({
  from: { opacity: 0, transform: "translateY(64px)" },
  to: { opacity: 1, transform: "translateY(0)" },
});

`;

/** `name` shows as the title; the file default-exports the component. */
export const newArtboardSource = (kind: ArtboardKind, name: string): string => {
  const title = escapeText(name.replaceAll(/\s+/gu, " ").trim() || "Untitled");
  const heading = `<h1 {...stylex.attrs(styles.title)}>${title}</h1>`;
  const video = kind === "video";

  return `import * as stylex from "@stylexjs/stylex";
${video ? 'import { Clip } from "areia";\n' : ""}
${video ? RISE : ""}const styles = stylex.create({
  root: {
${ROOT[kind]}
  },
  title: {
${TITLE[kind]}
  },
});

export default function ${componentName(name)}() {
  return (
    <div {...stylex.attrs(styles.root)}>
${video ? `      <Clip start={0} duration={3000}>\n        ${heading}\n      </Clip>` : `      ${heading}`}
    </div>
  );
}
`;
};
