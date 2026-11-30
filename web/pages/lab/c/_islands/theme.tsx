// Lab C theme toggle island: flips the page between the dark `shipyard`
// theme (default) and `shipyard-light`, and remembers the choice.

import { atom } from "ilha";
import { Moon, Sun } from "lucide";
import { Lucide } from "./ui";

const DARK = "shipyard";
const LIGHT = "shipyard-light";
const KEY = "lab-c-theme";

export function ThemeToggle() {
  const theme = atom(DARK);

  if (typeof window !== "undefined" && theme() === DARK) {
    const stored = window.localStorage.getItem(KEY);
    const initial = stored === LIGHT ? LIGHT : DARK;
    theme.set(initial);
    document.documentElement.setAttribute("data-theme", initial);
  }

  const light = theme() === LIGHT;
  return (
    <button
      type="button"
      class="btn btn-ghost btn-sm btn-circle"
      aria-label={light ? "Switch to dark theme" : "Switch to light theme"}
      title={light ? "Dark" : "Light"}
      onclick={() => {
        const next = light ? DARK : LIGHT;
        theme.set(next);
        document.documentElement.setAttribute("data-theme", next);
        window.localStorage.setItem(KEY, next);
      }}
    >
      <Lucide node={light ? Sun : Moon} size={16} />
    </button>
  );
}
