import * as stylex from "@stylexjs/stylex";
import { colors } from "coatx/tokens.stylex";

/** The export dialog: dense and quiet, like the right panel. */
export const styles = stylex.create({
  actions: { display: "flex", gap: 8, justifyContent: "flex-end" },
  check: { alignItems: "center", cursor: "pointer", display: "flex", gap: 8, height: 24 },
  checkered: {
    backgroundColor: "#fff",
    backgroundImage: "repeating-conic-gradient(#e4e4e7 0 25%, #fff 0 50%)",
    backgroundSize: "16px 16px",
  },
  content: {
    color: colors.foreground,
    fontSize: 13,
    maxHeight: "90dvh",
    maxWidth: "min(480px, calc(100vw - 32px))",
    overflowY: "auto",
    width: "100%",
  },
  failed: { color: colors.destructive },
  field: { alignItems: "center", display: "flex", gap: 12, justifyContent: "space-between" },
  head: { alignItems: "center", display: "flex", justifyContent: "space-between" },
  note: { color: colors.mutedForeground, margin: 0 },
  panel: { display: "flex", flexDirection: "column", gap: 10 },
  progress: { accentColor: colors.primary, height: 6, width: "100%" },
  preview: {
    alignItems: "center",
    backgroundColor: colors.muted,
    borderColor: colors.border,
    borderRadius: 8,
    borderStyle: "solid",
    borderWidth: 1,
    display: "flex",
    height: 220,
    justifyContent: "center",
    overflow: "hidden",
    padding: 8,
  },
  select: {
    backgroundColor: colors.background,
    borderColor: colors.border,
    borderRadius: 6,
    borderStyle: "solid",
    borderWidth: 1,
    color: colors.foreground,
    font: "inherit",
    height: 28,
    minWidth: 160,
    paddingInline: 6,
  },
  shot: { maxHeight: "100%", maxWidth: "100%", objectFit: "contain" },
  status: { margin: 0, minHeight: 18 },
});
