import * as stylex from "@stylexjs/stylex";

const pop = stylex.keyframes({
  from: { opacity: 0, transform: "translateY(16px) scale(0.92)" },
  to: { opacity: 1, transform: "none" },
});

const styles = stylex.create({
  image: { animationDelay: "120ms" },
  list: {
    display: "flex",
    fontFamily: "system-ui, sans-serif",
    gap: "1.4vmin",
    left: "8vmin",
    listStyle: "none",
    margin: 0,
    padding: 0,
    position: "absolute",
    top: "8vmin",
  },
  shore: {
    animationDuration: "450ms",
    animationFillMode: "both",
    animationName: pop,
    animationTimingFunction: "cubic-bezier(0.22, 1, 0.36, 1)",
    backgroundColor: "#13333d",
    borderRadius: 999,
    color: "#fbe9cf",
    fontSize: "2.4vmin",
    fontWeight: 600,
    paddingBlock: "1.2vmin",
    paddingInline: "2.4vmin",
  },
  video: { animationDelay: "240ms" },
});

/** Its times count from the start of the clip around it. */
export const Shores = () => (
  <ul {...stylex.attrs(styles.list)}>
    <li {...stylex.attrs(styles.shore)}>Website</li>
    <li {...stylex.attrs(styles.shore, styles.image)}>Image</li>
    <li {...stylex.attrs(styles.shore, styles.video)}>Video</li>
  </ul>
);
