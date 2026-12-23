import * as stylex from "@stylexjs/stylex";
import { colors } from "coatx/tokens.stylex";
import { atom, watch } from "ilha";

const styles = stylex.create({
  loading: {
    alignItems: "center",
    color: colors.mutedForeground,
    display: "flex",
    height: "100vh",
    justifyContent: "center",
  },
});

/** The editor needs a browser from its first line, so the server sends a shell. */
const Shell = () => {
  const client = atom.lazy<typeof import("../editor/editor.tsx") | null>(() => null, {
    snapshot: false,
  });

  watch.once(async () => {
    // Known at build time, so the server bundle leaves the whole editor out.
    if (!import.meta.env.SSR) {
      client.set(await import("../editor/editor.tsx"));
    }
  });

  const { Editor } = client() ?? {};

  return Editor ? <Editor /> : <main {...stylex.attrs(styles.loading)}>Loading the editor…</main>;
};

export default Shell;
