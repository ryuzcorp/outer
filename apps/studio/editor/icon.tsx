import { h } from "ilha";
import type { JSX } from "ilha/jsx-runtime";
import type { IconNode } from "lucide";

type IconTag = "circle" | "line" | "path" | "polygon" | "polyline" | "rect";

export const Icon = ({ icon }: { readonly icon: IconNode }) => (
  <svg
    aria-hidden="true"
    fill="none"
    height="16"
    stroke="currentColor"
    stroke-linecap="round"
    stroke-linejoin="round"
    stroke-width="2"
    viewBox="0 0 24 24"
    width="16"
  >
    {icon.map(([tag, attributes]) => {
      // SAFETY: Lucide types tags as string, but only draws with these.
      const name = tag as IconTag;

      // SAFETY: Lucide's attributes are plain SVG geometry for that tag.
      return h(name, attributes as JSX.IntrinsicElements[IconTag]);
    })}
  </svg>
);
