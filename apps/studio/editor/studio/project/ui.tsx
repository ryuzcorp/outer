import * as stylex from "@stylexjs/stylex";
import type { View } from "ilha";

const styles = stylex.create({
  avatar: {
    alignItems: "center",
    borderRadius: "50%",
    color: "#fff",
    display: "flex",
    fontSize: 14,
    fontWeight: 700,
    height: 40,
    justifyContent: "center",
    width: 40,
  },
  badge: {
    backgroundColor: "#eef2ff",
    borderRadius: 999,
    color: "#4338ca",
    display: "inline-block",
    fontSize: 12,
    fontWeight: 600,
    padding: "4px 12px",
  },
  button: {
    backgroundColor: "#4f46e5",
    borderRadius: 8,
    color: "#fff",
    display: "inline-block",
    fontSize: 15,
    fontWeight: 600,
    padding: "12px 24px",
    textDecoration: "none",
  },
  buttonGhost: {
    backgroundColor: "#fff",
    borderColor: "#e2e8f0",
    borderStyle: "solid",
    borderWidth: 1,
    color: "#0f172a",
  },
  card: {
    backgroundColor: "#fff",
    borderColor: "#e2e8f0",
    borderRadius: 12,
    borderStyle: "solid",
    borderWidth: 1,
    padding: 24,
  },
  footer: {
    borderColor: "#e2e8f0",
    borderStyle: "solid",
    borderTopWidth: 1,
    color: "#64748b",
    display: "flex",
    fontSize: 13,
    justifyContent: "space-between",
    marginTop: 64,
    padding: "24px 48px",
  },
  h1: {
    color: "#0f172a",
    fontSize: 52,
    fontWeight: 800,
    letterSpacing: -1,
    lineHeight: 1.05,
    margin: 0,
  },
  h2: {
    color: "#0f172a",
    fontSize: 30,
    fontWeight: 700,
    margin: "0 0 12px",
  },
  lead: { color: "#475569", fontSize: 18, lineHeight: 1.6, margin: "16px 0 0" },
  nav: {
    alignItems: "center",
    display: "flex",
    gap: 28,
    padding: "20px 48px",
  },
  navBrand: { color: "#0f172a", fontSize: 20, fontWeight: 800 },
  navLink: { color: "#475569", fontSize: 15, textDecoration: "none" },
  navSpacer: { flexGrow: 1 },
  page: {
    backgroundColor: "#fff",
    boxSizing: "border-box",
    color: "#0f172a",
    fontFamily: "system-ui, sans-serif",
    minHeight: "100vh",
  },
  price: { color: "#0f172a", fontSize: 44, fontWeight: 800, margin: "8px 0" },
  row: { display: "flex", gap: 16 },
});

export const Badge = ({ children }: { children: string }) => (
  <span {...stylex.attrs(styles.badge)}>{children}</span>
);

export const Button = ({ children, ghost }: { children: string; ghost?: boolean }) => (
  <a {...stylex.attrs(styles.button, ghost === true && styles.buttonGhost)}>{children}</a>
);

export const Card = ({ children }: { children: View }) => (
  <div {...stylex.attrs(styles.card)}>{children}</div>
);

const initials = (name: string): string =>
  name
    .split(" ")
    .map((part) => part[0])
    .join("");

export const Avatar = ({ color, name }: { color: string; name: string }) => (
  <div {...stylex.attrs(styles.avatar)} style={{ backgroundColor: color }}>
    {initials(name)}
  </div>
);

export const Nav = () => (
  <nav {...stylex.attrs(styles.nav)}>
    <span {...stylex.attrs(styles.navBrand)}>Northwind</span>
    <a {...stylex.attrs(styles.navLink)} href="#">
      Product
    </a>
    <a {...stylex.attrs(styles.navLink)} href="#">
      Pricing
    </a>
    <a {...stylex.attrs(styles.navLink)} href="#">
      Blog
    </a>
    <a {...stylex.attrs(styles.navLink)} href="#">
      Docs
    </a>
    <span {...stylex.attrs(styles.navSpacer)} />
    <Button ghost>Sign in</Button>
  </nav>
);

export const Footer = () => (
  <footer {...stylex.attrs(styles.footer)}>
    <span>Northwind Traders, Bergen</span>
    <span>Prices include VAT where it applies.</span>
  </footer>
);

export const { page } = styles;
export const { h1 } = styles;
export const { h2 } = styles;
export const { lead } = styles;
export const { price } = styles;
export const { row } = styles;
