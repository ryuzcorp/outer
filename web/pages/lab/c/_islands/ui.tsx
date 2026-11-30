// Lab C shared island bits: Lucide glyphs rendered through a tiny Ilha
// component (same approach as the console islands: the `lucide` vanilla
// package's per-icon `IconNode` exports render with no DOM, no CDN and no
// `createIcons()` scanning), plus a copy-to-clipboard button.

import { atom, h } from "ilha";
import {
  Check,
  Copy,
  type IconNode,
} from "lucide";

export function Lucide({
  node,
  size = 18,
  label,
  cls,
}: {
  node: IconNode;
  size?: number;
  label?: string;
  cls?: string;
}) {
  return (
    <svg
      width={size}
      height={size}
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      stroke-width="1.5"
      stroke-linecap="round"
      stroke-linejoin="round"
      role={label ? "img" : "presentation"}
      class={cls}
      aria-hidden={label ? undefined : "true"}
    >
      {node.map(([tag, attrs], i) => h(tag, { ...attrs, key: i }))}
    </svg>
  );
}

export function CopyButton({
  value,
  label,
}: {
  value: string;
  label: string;
}) {
  const copied = atom(false);
  return (
    <button
      type="button"
      class="btn btn-sm shrink-0 gap-1.5"
      aria-label={label}
      title={copied() ? "Copied" : label}
      onclick={() => {
        const done = () => {
          copied.set(true);
          window.setTimeout(() => copied.set(false), 1500);
        };
        if (navigator.clipboard?.writeText) {
          navigator.clipboard.writeText(value).then(done, () => {});
        } else {
          const area = document.createElement("textarea");
          area.value = value;
          document.body.appendChild(area);
          area.select();
          document.execCommand("copy");
          document.body.removeChild(area);
          done();
        }
      }}
    >
      {copied() ? <Lucide node={Check} size={14} /> : <Lucide node={Copy} size={14} />}
      <span aria-live="polite">{copied() ? "Copied" : "Copy"}</span>
    </button>
  );
}
