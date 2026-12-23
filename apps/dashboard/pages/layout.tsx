import type { View } from "ilha";

// The import order is the cascade: ui-sdk base, coatx, document defaults,
// then this app's own StyleX.
import "./ui-sdk-layer.css";
import "./coatx-layer.css";
import "./app.css";

if (import.meta.env.DEV && !import.meta.env.SSR) {
  import("virtual:stylex:runtime");
}

const Layout = ({ children }: { children?: View }) => children;

export default Layout;
