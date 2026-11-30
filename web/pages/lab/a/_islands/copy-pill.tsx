// Lab A copy-pill island: the MCP endpoint URL with a copy button and
// transient "Copied" feedback. The URL itself renders server-side, so it
// stays readable without JS.

import { atom } from "ilha";

export function CopyPill({ value }: { value: string }) {
  const copied = atom(false);
  return (
    <span class="inline-flex max-w-full items-center gap-1 rounded-full border border-base-300 bg-base-100 py-1 pl-4 pr-1 font-mono text-sm">
      <span class="truncate">{value}</span>
      <button
        type="button"
        class="btn btn-brand btn-sm rounded-full px-3"
        aria-label={copied() ? "Copied" : `Copy ${value}`}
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
        {copied() ? "Copied" : "Copy"}
      </button>
    </span>
  );
}
