// Lab C connect-terminal island: a terminal-style card showing the one
// thing an agent needs — the Outer MCP endpoint — with a copy button and
// one plain-language setup line per client. No per-client CLI commands:
// those change faster than a landing prototype should claim.

import { atom } from "ilha";
import { Bot, MessagesSquare, Sparkles, TerminalSquare, type IconNode } from "lucide";
import { CopyButton, Lucide } from "./ui";

const MCP_URL = "https://outer.now/mcp";

interface Client {
  id: string;
  name: string;
  icon: IconNode;
  line: string;
}

const CLIENTS: Client[] = [
  {
    id: "claude",
    name: "Claude",
    icon: Sparkles,
    line: "In Claude Code, add outer.now/mcp as an MCP server, then describe the app you want.",
  },
  {
    id: "chatgpt",
    name: "ChatGPT",
    icon: MessagesSquare,
    line: "In ChatGPT, connect outer.now/mcp as an MCP server, then describe the app you want.",
  },
  {
    id: "codex",
    name: "Codex",
    icon: TerminalSquare,
    line: "In Codex, add outer.now/mcp as an MCP server, then describe the app you want.",
  },
  {
    id: "any",
    name: "Any MCP client",
    icon: Bot,
    line: "Point any MCP client at the endpoint below, then describe the app you want.",
  },
];

export function ConnectTerminal() {
  const tab = atom(CLIENTS[0].id);
  const current =
    CLIENTS.find((c) => c.id === tab()) ?? CLIENTS[0];
  return (
    <div>
      <div
        class="tabs tabs-box tabs-sm mb-3 flex-wrap"
        role="tablist"
        aria-label="Choose your agent"
      >
        {CLIENTS.map((c) => (
          <button
            type="button"
            role="tab"
            aria-selected={c.id === tab()}
            class={"tab gap-1.5 " + (c.id === tab() ? "tab-active" : "")}
            onclick={() => tab.set(c.id)}
          >
            <Lucide node={c.icon} size={14} />
            {c.name}
          </button>
        ))}
      </div>
      <p class="min-h-12 text-sm opacity-80">{current.line}</p>
      <div class="mt-3 flex items-center gap-2 rounded-xl bg-base-200 p-2 pl-3">
        <span class="font-mono text-sm text-accent" aria-hidden="true">
          {"$"}
        </span>
        <code class="min-w-0 flex-1 truncate font-mono text-sm">{MCP_URL}</code>
        <CopyButton value={MCP_URL} label="Copy the MCP endpoint URL" />
      </div>
      <p class="mt-3 text-xs opacity-60">
        Open beta: anyone can sign up with an email. Your agent does the
        building — Outer runs what it ships.
      </p>
    </div>
  );
}
