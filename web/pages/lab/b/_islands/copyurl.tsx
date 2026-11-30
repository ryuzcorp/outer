// Concept B copy control: shows the Outer MCP endpoint URL with a
// copy button and "Copied" feedback (same clipboard pattern as the
// console CopyButton).
import { atom } from "ilha";
import { CheckIcon, CopyIcon } from "./icons.tsx";

export const MCP_URL = "https://outer.now/mcp";

export function CopyUrl({ id }: { id?: string }) {
  const copied = atom(false);
  const inputId = id ?? "lab-b-mcp-url";
  return (
    <div class="flex w-full max-w-xl flex-col gap-2 sm:flex-row sm:items-center">
      <label class="sr-only" for={inputId}>
        Your agent connects to this address
      </label>
      <input
        id={inputId}
        type="text"
        readonly
        value={MCP_URL}
        class="input input-bordered w-full flex-1 bg-base-100 font-mono text-sm"
        onclick={(e: Event) => (e.target as HTMLInputElement).select()}
      />
      <button
        type="button"
        class={copied() ? "btn btn-success btn-sm shrink-0 sm:btn-md" : "btn btn-neutral btn-sm shrink-0 sm:btn-md"}
        onclick={() => {
          const done = () => {
            copied.set(true);
            window.setTimeout(() => copied.set(false), 1600);
          };
          if (navigator.clipboard?.writeText) {
            navigator.clipboard.writeText(MCP_URL).then(done, () => {});
          } else {
            const area = document.createElement("textarea");
            area.value = MCP_URL;
            document.body.appendChild(area);
            area.select();
            document.execCommand("copy");
            document.body.removeChild(area);
            done();
          }
        }}
      >
        {copied() ? <CheckIcon /> : <CopyIcon />}
        {copied() ? "Copied" : "Copy address"}
      </button>
    </div>
  );
}
