// Console Code view (wave 2 (e)): a read-only window into the app's repo.
//
// Tabs: Files (version picker + tree + viewer with line numbers) and Changes
// (one commit's files with +/- counts plus its unified patch, with an
// optional compare-against-live). Everything loads through the registered
// actions in `../actions/code.ts`, never by direct fetch.
//
// No syntax highlighting library: the console CSP only hashes inline
// scripts/styles, so a highlighter would churn the bundle and the CSP for
// cosmetic value. Plain monospace with line numbers keeps every byte
// server-rendered and the CSP intact.
import * as stylex from "@stylexjs/stylex";
import { atom, watch } from "ilha";
import type { View } from "ilha";

import { alert } from "coatx/alert";
import { badge } from "coatx/badge";
import { button } from "coatx/button";
import { card } from "coatx/card";
import { checkbox, checkboxIndicator } from "coatx/checkbox";
import { colors } from "coatx/tokens.stylex";
import { field } from "coatx/field";
import { label } from "coatx/label";
import { nativeSelect } from "coatx/native-select";
import { skeleton } from "coatx/skeleton";
import { tabs, tabsList, tabsTab } from "coatx/tabs";
import { Checkbox, CheckboxIndicator } from "@ilha/ui-sdk/checkbox";
import { Tabs, TabsList, TabsTab } from "@ilha/ui-sdk/tabs";

import { x, ui } from "../ui.stylex.ts";
import { statusTokens } from "../theme.stylex.ts";

import { shortSha, when, type ConsoleDeploy } from "../api.ts";
import { CopyButton, timeAgo, type Panel } from "../common.tsx";
import {
  actions,
  type CompareResult,
  type DiffFile,
  type DiffResult,
  type FileResult,
  type HistoryResult,
  type TreeResult,
} from "../actions/code.ts";
import { adminCodeActions } from "../actions/admin-code.ts";
import { DeploysIcon } from "../icons.tsx";

const [treeAction, fileAction, historyAction, diffAction, compareAction] = actions;

const s = stylex.create({
  anchor: {
    color: colors.primary,
    cursor: "pointer",
    ":hover": { textDecoration: "underline" },
  },
  badgeOk: {
    alignItems: "center",
    backgroundColor: "color-mix(in oklab, #1e7a4c 14%, transparent)",
    borderRadius: "9999px",
    color: statusTokens.success,
    display: "inline-flex",
    fontSize: "0.75rem",
    fontWeight: 600,
    paddingBlock: "0.125rem",
    paddingInline: "0.5rem",
    whiteSpace: "nowrap",
  },
  badgeWarn: {
    alignItems: "center",
    backgroundColor: "color-mix(in oklab, #94620c 14%, transparent)",
    borderRadius: "9999px",
    color: statusTokens.warning,
    display: "inline-flex",
    fontSize: "0.75rem",
    fontWeight: 600,
    paddingBlock: "0.125rem",
    paddingInline: "0.5rem",
    whiteSpace: "nowrap",
  },
  changeList: {
    display: "flex",
    flexDirection: "column",
    listStyle: "none",
    margin: 0,
    padding: 0,
  },
  changeRow: { alignItems: "center", display: "flex", fontSize: "13px", gap: "0.5rem" },
  codeGrid: {
    display: "grid",
    gap: "1rem",
    gridTemplateColumns: "minmax(0, 1fr)",
    "@media (min-width: 1024px)": { gridTemplateColumns: "minmax(0, 1fr) minmax(0, 2fr)" },
  },
  diffAdd: { backgroundColor: "color-mix(in oklab, #1e7a4c 12%, transparent)" },
  diffDel: { backgroundColor: "color-mix(in oklab, #b4321f 12%, transparent)" },
  diffHunk: { opacity: 0.6 },
  filePane: {
    "@media (min-width: 1024px)": {
      borderLeftColor: colors.border,
      borderLeftStyle: "solid",
      borderLeftWidth: "1px",
      paddingLeft: "1rem",
    },
  },
  hideSm: { "@media (max-width: 639px)": { display: "none" } },
  iconCircle: { backgroundColor: colors.muted, height: "2.75rem", width: "2.75rem" },
  mb2: { marginBottom: "0.5rem" },
  pt3: { paddingTop: "0.75rem" },
  scrollMt: { scrollMarginTop: "1rem" },
  skelLg: { height: "7rem" },
  skelMd: { height: "5rem" },
  skelSm: { height: "2.25rem" },
  skelXl: { height: "16rem" },
  tabCap: { textTransform: "capitalize" },
  treeFile: {
    alignItems: "center",
    backgroundColor: "transparent",
    borderStyle: "none",
    borderWidth: 0,
    borderRadius: "0.375rem",
    cursor: "pointer",
    display: "flex",
    fontSize: "13px",
    gap: "0.5rem",
    minWidth: 0,
    paddingBlock: "0.25rem",
    paddingInline: "0.5rem",
    textAlign: "left",
    width: "100%",
    ":hover": { backgroundColor: colors.muted },
  },
  treeFileOn: { backgroundColor: colors.muted, fontWeight: 600 },
  treeList: { listStyle: "none", margin: 0, minWidth: 0, padding: 0 },
  treeScroll: { maxHeight: "480px" },
  treeSub: { paddingLeft: "0.75rem" },
  treeSummary: {
    borderRadius: "0.375rem",
    cursor: "pointer",
    fontSize: "13px",
    fontWeight: 500,
    minWidth: 0,
    paddingBlock: "0.25rem",
    paddingInline: "0.5rem",
    ":hover": { backgroundColor: colors.muted },
  },
  versionBar: {
    "@media (min-width: 640px)": { alignItems: "center", flexDirection: "row" },
  },
  w10: { width: "2.5rem" },
});

function Loading({ label }: { label: string }) {
  return (
    <div class={x(ui.minW0, ui.flexCol, ui.gap3)} role="status" aria-label={label}>
      <div class={`${skeleton()} ${x(ui.wFull, s.skelLg)}`} aria-hidden="true" />
      <div class={`${skeleton()} ${x(ui.wFull, s.skelXl)}`} aria-hidden="true" />
      <span class={x(ui.srOnly)}>Loading…</span>
    </div>
  );
}

function Err({ message, onRetry }: { message: string; onRetry?: () => void }) {
  return (
    <div class={x(ui.minW0, ui.flexCol, ui.gap3)}>
      <div class={`${alert({ variant: "destructive" })} ${x(ui.minW0)}`} role="alert">
        <span class={x(ui.minW0, ui.breakWords)}>Couldn't load this view: {message}</span>
      </div>
      {onRetry && (
        <div class={x(ui.minW0)}>
          <button
            type="button"
            class={button({ size: "sm", variant: "outline" })}
            onclick={onRetry}
          >
            Retry
          </button>
        </div>
      )}
    </div>
  );
}

function Empty({ title, children }: { title: string; children?: View }) {
  return (
    <section class={`${card()} ${x(ui.minW0)}`} role="status" aria-label={title}>
      <div class={x(ui.minW0, ui.flexCol, ui.itemsCenter, ui.gap2, ui.py8, ui.textCenter)}>
        <span
          class={x(
            s.iconCircle,
            ui.flex,
            ui.itemsCenter,
            ui.justifyCenter,
            ui.roundedFull,
            ui.opacity70,
          )}
          aria-hidden="true"
        >
          <DeploysIcon />
        </span>
        <h3 class={x(ui.m0, ui.minW0, ui.textBase, ui.fontSemibold)}>{title}</h3>
        {children && <p class={x(ui.m0, ui.minW0, ui.textSm, ui.opacity60)}>{children}</p>}
      </div>
    </section>
  );
}

export function fmtSize(size: number): string {
  if (size < 1024) {
    return `${size} B`;
  }
  if (size < 1024 * 1024) {
    return `${(size / 1024).toFixed(1)} KiB`;
  }
  return `${(size / (1024 * 1024)).toFixed(1)} MiB`;
}

function statusBadge(status: string): string {
  if (status === "A") {
    return x(s.badgeOk);
  }
  if (status === "D") {
    return badge({ variant: "destructive" });
  }
  if (status === "M") {
    return x(s.badgeWarn);
  }
  return badge({ variant: "secondary" });
}

// --- File tree ---------------------------------------------------------------

interface TreeNode {
  name: string;
  path: string;
  size: number | null;
  children: TreeNode[];
}

function buildTree(files: { path: string; size: number }[]): TreeNode[] {
  const root: TreeNode[] = [];
  for (const file of files) {
    const parts = file.path.split("/");
    let level = root;
    let prefix = "";
    for (let i = 0; i < parts.length; i++) {
      prefix = prefix ? `${prefix}/${parts[i]}` : parts[i];
      const last = i === parts.length - 1;
      let node = level.find((n) => n.name === parts[i] && (n.size === null) !== last);
      if (!node) {
        node = { name: parts[i], path: prefix, size: last ? file.size : null, children: [] };
        level.push(node);
      }
      if (last) {
        node.size = file.size;
      } else {
        level = node.children;
      }
    }
  }
  const sort = (nodes: TreeNode[]): void => {
    nodes.sort((a, b) => {
      const dir = (b.size === null ? 1 : 0) - (a.size === null ? 1 : 0);
      return dir !== 0 ? dir : a.name.localeCompare(b.name);
    });
    for (const node of nodes) {
      sort(node.children);
    }
  };
  sort(root);
  return root;
}

function TreeNodes({
  nodes,
  depth,
  selected,
  onSelect,
}: {
  nodes: TreeNode[];
  depth: number;
  selected: string | null;
  onSelect: (path: string) => void;
}) {
  return (
    <ul class={depth > 0 ? x(s.treeList, s.treeSub) : x(s.treeList)}>
      {nodes.map((node) =>
        node.size === null ? (
          <li key={node.path} class={x(ui.minW0)}>
            <details open={depth < 2} class={x(ui.minW0)}>
              <summary class={x(s.treeSummary, ui.truncate)} title={node.path}>
                {node.name}/
              </summary>
              <TreeNodes
                nodes={node.children}
                depth={depth + 1}
                selected={selected}
                onSelect={onSelect}
              />
            </details>
          </li>
        ) : (
          <li key={node.path} class={x(ui.minW0)}>
            <button
              type="button"
              class={selected === node.path ? x(s.treeFile, s.treeFileOn) : x(s.treeFile)}
              title={`${node.path} (${fmtSize(node.size)})`}
              onclick={() => onSelect(node.path)}
            >
              <span class={x(ui.minW0, ui.flex1, ui.truncate, ui.fontMono)}>{node.name}</span>
              <span class={x(ui.shrink0, ui.textXs, ui.opacity50)}>{fmtSize(node.size)}</span>
            </button>
          </li>
        ),
      )}
    </ul>
  );
}

// --- Unified diff --------------------------------------------------------------

function splitSections(patch: string): { path: string; lines: string[] }[] {
  const sections: { path: string; lines: string[] }[] = [];
  let current: { path: string; lines: string[] } | null = null;
  for (const line of patch.split("\n")) {
    if (line.startsWith("diff --git ")) {
      const rest = line.slice("diff --git ".length).split(" ");
      const raw = rest.length > 1 ? rest[1].slice(2) : rest[0];
      current = { path: raw.replace(/^"|"$/g, ""), lines: [] };
      sections.push(current);
    } else if (current) {
      current.lines.push(line);
    }
  }
  return sections;
}

function diffLineClass(line: string): string {
  if (line.startsWith("+") && !line.startsWith("+++")) {
    return x(s.diffAdd);
  }
  if (line.startsWith("-") && !line.startsWith("---")) {
    return x(s.diffDel);
  }
  if (line.startsWith("@@")) {
    return x(s.diffHunk);
  }
  return "";
}

function DiffSection({ path, lines }: { path: string; lines: string[] }) {
  const big = lines.length > 120;
  const body = (
    <ol class={`log-list ${x(ui.m0)}`} aria-label={`Patch for ${path}`}>
      {lines.map((line, i) => (
        <li key={i} class={`log-line ${diffLineClass(line)}`}>
          <code>{line === "" ? " " : line}</code>
        </li>
      ))}
    </ol>
  );
  if (!big) {
    return body;
  }
  return (
    <details class={x(ui.minW0)}>
      <summary
        class={`${button({ size: "sm", variant: "outline" })} ${x(s.mb2)}`}
        title={`Show all ${lines.length} patch lines for ${path}`}
      >
        Show all {lines.length} lines
      </summary>
      {body}
    </details>
  );
}

// --- The view ------------------------------------------------------------------

export function CodeView({
  slug,
  deploys,
  initialSha,
  initialTab,
  onPickSha,
  onSwitchTab,
  admin,
}: {
  slug: string;
  deploys: ConsoleDeploy[];
  initialSha: string | null;
  initialTab: "files" | "changes";
  onPickSha: (sha: string | null) => void;
  onSwitchTab: (tab: "files" | "changes") => void;
  /** Admin inspection mode (moderation queue): read through the
      admin-guarded endpoints, since the role-scoped ones 404 for apps
      the admin has no role on. Read-only; every read is audited. */
  admin?: boolean;
}) {
  const tree = atom<Panel<TreeResult>>({ kind: "loading" });
  const history = atom<Panel<HistoryResult>>({ kind: "loading" });
  const filePath = atom<string | null>(null);
  const file = atom<Panel<FileResult>>({ kind: "loading" });
  const wrap = atom(true);
  const diff = atom<Panel<DiffResult>>({ kind: "loading" });
  const diffSha = atom<string | null>(null);
  const compareOn = atom(false);
  const compared = atom<Panel<CompareResult>>({ kind: "loading" });

  // One generation per version: late responses for a previous sha never
  // repaint the new one.
  let epoch = 0;

  function liveSha(): string | null {
    const h = history();
    return h.kind === "ready" ? h.value.live_sha : null;
  }
  function currentSha(): string | null {
    const t = tree();
    if (t.kind === "ready") {
      return t.value.sha;
    }
    return initialSha;
  }

  async function loadHistory(): Promise<void> {
    const my = epoch;
    try {
      const value = (await (admin
        ? adminCodeActions.history({ slug })
        : historyAction.run({ slug }))) as HistoryResult;
      if (epoch === my) {
        history.set({ kind: "ready", value });
      }
    } catch (err: unknown) {
      if (epoch === my) {
        history.set({ kind: "error", message: String(err) });
      }
    }
  }
  async function loadTree(sha: string | null): Promise<void> {
    const my = epoch;
    tree.set({ kind: "loading" });
    try {
      const value = (await (admin
        ? adminCodeActions.tree({ slug, sha: sha ?? undefined })
        : treeAction.run({ slug, sha: sha ?? undefined }))) as TreeResult;
      if (epoch !== my) {
        return;
      }
      tree.set({ kind: "ready", value });
      // Preselect the first file the viewer can actually show (at or
      // under the server's 256 KiB blob cap, see `MAX_READ_BYTES` in
      // `git/local.rs`) so the viewer is never an empty well.
      const first = value.files.find((f) => f.size <= 256 * 1024) ?? value.files[0];
      if (!filePath() && first) {
        void openFile(first.path, value.sha);
      }
    } catch (err: unknown) {
      if (epoch === my) {
        tree.set({ kind: "error", message: String(err) });
      }
    }
  }

  async function openFile(path: string, sha: string | null): Promise<void> {
    filePath.set(path);
    file.set({ kind: "loading" });
    const my = epoch;
    try {
      const value = (await (admin
        ? adminCodeActions.file({ slug, path, sha: sha ?? undefined })
        : fileAction.run({ slug, path, sha: sha ?? undefined }))) as FileResult;
      if (epoch === my) {
        file.set({ kind: "ready", value });
      }
    } catch (err: unknown) {
      if (epoch === my) {
        file.set({ kind: "error", message: String(err) });
      }
    }
  }

  async function loadDiff(sha: string | null): Promise<void> {
    if (!sha) {
      return;
    }
    const my = epoch;
    diff.set({ kind: "loading" });
    try {
      const value = (await (admin
        ? adminCodeActions.diff({ slug, sha })
        : diffAction.run({ slug, sha }))) as DiffResult;
      if (epoch === my) {
        diff.set({ kind: "ready", value });
      }
    } catch (err: unknown) {
      if (epoch === my) {
        diff.set({ kind: "error", message: String(err) });
      }
    }
  }

  async function loadCompare(from: string, to: string): Promise<void> {
    const my = epoch;
    compared.set({ kind: "loading" });
    try {
      const value = (await (admin
        ? adminCodeActions.compare({ slug, from, to })
        : compareAction.run({ slug, from, to }))) as CompareResult;
      if (epoch === my) {
        compared.set({ kind: "ready", value });
      }
    } catch (err: unknown) {
      if (epoch === my) {
        compared.set({ kind: "error", message: String(err) });
      }
    }
  }

  function reload(): void {
    epoch += 1;
    void loadHistory();
    void loadTree(initialSha);
    if (initialTab === "changes") {
      void loadDiff(initialSha ?? liveSha());
    }
  }

  function switchTab(next: "files" | "changes"): void {
    if (next === initialTab) {
      return;
    }
    onSwitchTab(next);
  }

  function toggleCompare(): void {
    const next = !compareOn();
    compareOn.set(next);
    if (next) {
      const from = currentSha();
      const to = liveSha();
      if (from && to && from !== to) {
        void loadCompare(from, to);
      }
    }
  }

  // Boot once per mount; the shell remounts CodeView per sha (keyed), so
  // each version loads its own data exactly once.
  watch.once(() => {
    epoch += 1;
    void loadHistory();
    void loadTree(initialSha);
  });

  const historyPanel = history();
  const treePanel = tree();
  const sha = currentSha();
  const live = liveSha();
  // The diff loads when the changes tab shows, however it was reached:
  // tab click (route update, no remount) or the Deploys deep link onto an
  // already-mounted version. The `diffSha` marker keeps it to one load per
  // version; the epoch inside `loadDiff` drops stale arrivals.
  if (initialTab === "changes" && sha && diffSha() !== sha) {
    diffSha.set(sha);
    void loadDiff(sha);
  }
  const deployBySha = new Map(deploys.map((d) => [d.sha, d]));

  if (historyPanel.kind === "ready" && historyPanel.value.commits.length === 0) {
    return <Empty title="No code yet">Commits your agent ships will show up here.</Empty>;
  }

  const commits = historyPanel.kind === "ready" ? historyPanel.value.commits : [];
  const pickerValue = sha ?? "";

  return (
    <div class={x(ui.minW0, ui.flexCol, ui.gap3)}>
      <div
        class={`${x(ui.minW0, ui.flex, ui.flexCol, ui.gap2, s.versionBar)}`}
        aria-label="Version"
      >
        <label class={`${field()} ${x(ui.minW0, ui.flex1)}`} for="code-version">
          <span class={`${label()} ${x(ui.minW0)}`}>
            <span
              class={x(ui.truncate)}
              title="The repo version to browse (recent commits with their deploy status)"
            >
              Version{live && sha === live ? " · live" : ""}
            </span>
          </span>
          {historyPanel.kind === "loading" && (
            <div class={`${skeleton()} ${x(ui.wFull, s.skelSm)}`} aria-hidden="true" />
          )}
          {historyPanel.kind === "error" && (
            <p class={`${x(ui.m0, ui.minW0, ui.breakWords, ui.textSm)}`} role="alert">
              <span class={x(ui.dangerText)}>
                Couldn&apos;t load versions: {historyPanel.message}
              </span>{" "}
              <button
                type="button"
                class={button({ size: "xs", variant: "outline" })}
                onclick={() => void loadHistory()}
              >
                Retry
              </button>
            </p>
          )}
          {historyPanel.kind === "ready" && (
            <select
              id="code-version"
              class={`${nativeSelect({ size: "sm" })} ${x(ui.wFull, ui.minW0)}`}
              value={pickerValue}
              onchange={(e: Event) => {
                const value = (e.target as HTMLSelectElement).value;
                onPickSha(value === live ? null : value);
              }}
            >
              {commits.map((c) => {
                const deploy = deployBySha.get(c.sha);
                const marks = [
                  c.sha === live ? "live" : null,
                  deploy ? deploy.status : null,
                ].filter(Boolean);
                const label = `${shortSha(c.sha)} · ${c.message.split("\n")[0] || "(no message)"} · ${timeAgo(c.at * 1000)}${marks.length > 0 ? ` · ${marks.join(", ")}` : ""}`;
                return (
                  <option
                    key={c.sha}
                    value={c.sha}
                    title={`${c.sha}\n${c.author} <${c.email}>\n${when(c.at * 1000)}\n\n${c.message}`}
                  >
                    {label}
                  </option>
                );
              })}
            </select>
          )}
        </label>
        <Tabs
          value={initialTab}
          onValueChange={(v) => {
            if (v === "files" || v === "changes") switchTab(v);
          }}
          class={tabs()}
          aria-label="Code sections"
        >
          <TabsList class={tabsList()}>
            <TabsTab
              value="files"
              class={(st) => `${tabsTab({ selected: st.selected })} ${x(s.tabCap)}`}
            >
              files
            </TabsTab>
            <TabsTab
              value="changes"
              class={(st) => `${tabsTab({ selected: st.selected })} ${x(s.tabCap)}`}
            >
              changes
            </TabsTab>
          </TabsList>
        </Tabs>
      </div>
      {initialTab === "changes" && live && sha && sha !== live && (
        <label class={x(ui.minW0, ui.flex, ui.itemsCenter, ui.gap2, ui.cursorPointer)}>
          <Checkbox
            checked={compareOn()}
            onCheckedChange={() => toggleCompare()}
            aria-label={`Diff this version against the live sha ${shortSha(live ?? "")}`}
            class={(st) => checkbox({ checked: st.checked })}
          >
            <CheckboxIndicator
              keepMounted
              class={(st) => checkboxIndicator({ checked: st.checked })}
            >
              ✓
            </CheckboxIndicator>
          </Checkbox>
          <span
            class={`${label()} ${x(ui.minW0, ui.truncate)}`}
            title={`Diff this version against the live sha ${shortSha(live)}`}
          >
            Compare with live ({shortSha(live)})
          </span>
        </label>
      )}
      <div class={x(ui.borderT, ui.hairline)} aria-hidden="true" />
      {initialTab === "files" ? (
        <FilesTab
          tree={treePanel}
          file={file()}
          filePath={filePath()}
          wrap={wrap()}
          onToggleWrap={() => wrap.set(!wrap())}
          onSelect={(path) => void openFile(path, sha)}
          onRetry={reload}
        />
      ) : (
        <ChangesTab
          diff={diff()}
          compared={compared()}
          compareOn={compareOn() && !!live && !!sha && sha !== live}
          live={live}
          onOpenVersion={(next) => onPickSha(next === live ? null : next)}
          onRetry={() => void loadDiff(sha)}
        />
      )}
    </div>
  );
}

function FilesTab({
  tree,
  file,
  filePath,
  wrap,
  onToggleWrap,
  onSelect,
  onRetry,
}: {
  tree: Panel<TreeResult>;
  file: Panel<FileResult>;
  filePath: string | null;
  wrap: boolean;
  onToggleWrap: () => void;
  onSelect: (path: string) => void;
  onRetry: () => void;
}) {
  if (tree.kind === "loading") {
    return <Loading label="Loading files" />;
  }
  if (tree.kind === "error") {
    return <Err message={tree.message} onRetry={onRetry} />;
  }
  const nodes = buildTree(tree.value.files);
  return (
    <div class={x(ui.minW0, ui.flexCol, ui.gap3)}>
      {tree.value.truncated && (
        <p class={`${alert()} ${x(ui.m0, ui.minW0, ui.textSm2)}`} role="note">
          <span class={x(ui.minW0, ui.breakWords)}>
            Listing cut at {tree.value.files.length.toLocaleString()} files — narrow it with a
            version that touches fewer paths.
          </span>
        </p>
      )}
      <div class={`${x(ui.minW0, s.codeGrid)}`}>
        <div class={x(ui.minW0)} aria-label="File tree">
          <h2
            class={x(ui.m0, ui.minW0, ui.truncate, ui.textBase, ui.fontSemibold)}
            title={`${tree.value.files.length.toLocaleString()} files at ${tree.value.sha}`}
          >
            Files <span class={x(ui.opacity60)}>({tree.value.files.length.toLocaleString()})</span>
          </h2>
          {nodes.length === 0 ? (
            <p class={x(ui.m0, ui.minW0, ui.textSm, ui.opacity60)}>This version has no files.</p>
          ) : (
            <div class={`code-fill-tree ${x(ui.minW0, ui.overflowAuto, s.treeScroll)}`}>
              <TreeNodes nodes={nodes} depth={0} selected={filePath} onSelect={onSelect} />
            </div>
          )}
        </div>
        <div class={`${x(ui.minW0, s.filePane)}`}>
          <FileViewer
            file={file}
            filePath={filePath}
            wrap={wrap}
            onToggleWrap={onToggleWrap}
            onRetry={onRetry}
          />
        </div>
      </div>
    </div>
  );
}

function FileViewer({
  file,
  filePath,
  wrap,
  onToggleWrap,
  onRetry,
}: {
  file: Panel<FileResult>;
  filePath: string | null;
  wrap: boolean;
  onToggleWrap: () => void;
  onRetry: () => void;
}) {
  if (!filePath) {
    return (
      <p class={x(ui.m0, ui.minW0, ui.textSm, ui.opacity60)} aria-label="File viewer">
        Pick a file to read it.
      </p>
    );
  }
  if (file.kind === "loading") {
    return <Loading label="Loading file" />;
  }
  if (file.kind === "error") {
    return <Err message={file.message} onRetry={onRetry} />;
  }
  const value = file.value;
  const lines = value.text?.split("\n") ?? [];
  // A trailing newline leaves one empty phantom line; drop it so line
  // numbers match editors.
  if (lines.length > 0 && lines[lines.length - 1] === "") {
    lines.pop();
  }
  return (
    <div class={x(ui.minW0, ui.flexCol, ui.gap2)} aria-label={`File ${value.path}`}>
      <div class={x(ui.minW0)}>
        <div class={x(ui.minW0, ui.flex, ui.flexWrap, ui.itemsCenter, ui.gap2)}>
          <h2
            class={x(
              ui.m0,
              ui.minW0,
              ui.flex1,
              ui.truncate,
              ui.fontMono,
              ui.textSm,
              ui.fontSemibold,
            )}
            title={value.path}
          >
            {value.path}
          </h2>
          {value.kind === "text" && (
            <CopyButton value={value.text ?? ""} label="Copy file contents" />
          )}
          {value.kind === "text" && value.text && (
            <button
              type="button"
              class={`${button({ size: "sm", variant: "outline" })} ${x(ui.shrink0)}`}
              title="Download this version of the file"
              onclick={() => downloadFile(value.path, value.text ?? "")}
            >
              Download
            </button>
          )}
          <label
            class={x(ui.shrink0, ui.flex, ui.itemsCenter, ui.gap2, ui.cursorPointer)}
            title="Wrap long lines"
          >
            <span class={`${label()} ${x(ui.textXs)}`}>Wrap</span>
            <Checkbox
              checked={wrap}
              onCheckedChange={() => onToggleWrap()}
              aria-label="Wrap long lines"
              class={(st) => checkbox({ checked: st.checked })}
            >
              <CheckboxIndicator
                keepMounted
                class={(st) => checkboxIndicator({ checked: st.checked })}
              >
                ✓
              </CheckboxIndicator>
            </Checkbox>
          </label>
        </div>
        <p
          class={x(ui.m0, ui.minW0, ui.truncate, ui.textXs, ui.opacity60)}
          title={`SHA ${value.sha}`}
        >
          {shortSha(value.sha)} · {fmtSize(value.size)}
          {value.total_lines !== undefined && ` · ${value.total_lines.toLocaleString()} lines`}
        </p>
        {value.kind === "binary" && (
          <p class={`${alert()} ${x(ui.m0, ui.minW0, ui.textSm2)}`} role="note">
            <span class={x(ui.minW0, ui.breakWords)}>
              Binary file ({fmtSize(value.size)}) — not shown. Only the type and size leave the
              server.
            </span>
          </p>
        )}
        {value.kind === "too_large" && (
          <p class={`${alert()} ${x(ui.m0, ui.minW0, ui.textSm2)}`} role="note">
            <span class={x(ui.minW0, ui.breakWords)}>
              {value.path} is {fmtSize(value.size)}, over the 256 KiB read cap — not shown. Pick a
              smaller file or an earlier version.
            </span>
          </p>
        )}
        {value.kind === "text" && (
          <div class={x(ui.minW0)}>
            {value.truncated && (
              <p class={`${alert()} ${x(ui.m0, ui.minW0, ui.textSm2, s.mb2)}`} role="note">
                <span class={x(ui.minW0, ui.breakWords)}>
                  Shown text cut at 64 KiB of {fmtSize(value.size)} — the rest stays on the server.
                </span>
              </p>
            )}
            <ol
              class={`log-list code-fill-lines ${x(ui.m0)}`}
              aria-label={`Contents of ${value.path}`}
            >
              {lines.map((line, i) => (
                <li key={i} class={`log-line${wrap ? "" : " is-nowrap"}`}>
                  <span
                    class={`log-stream ${x(ui.shrink0, ui.textRight, s.w10)}`}
                    aria-hidden="true"
                  >
                    {i + 1}
                  </span>
                  <code>{line === "" ? " " : line}</code>
                </li>
              ))}
            </ol>
          </div>
        )}
      </div>
    </div>
  );
}

function downloadFile(path: string, text: string): void {
  const blob = new Blob([text], { type: "text/plain" });
  const url = URL.createObjectURL(blob);
  const link = document.createElement("a");
  link.href = url;
  link.download = path.split("/").pop() ?? "file";
  document.body.appendChild(link);
  link.click();
  link.remove();
  window.setTimeout(() => URL.revokeObjectURL(url), 1000);
}

function ChangesTab({
  diff,
  compared,
  compareOn,
  live,
  onOpenVersion,
  onRetry,
}: {
  diff: Panel<DiffResult>;
  compared: Panel<CompareResult>;
  compareOn: boolean;
  live: string | null;
  onOpenVersion: (sha: string) => void;
  onRetry: () => void;
}) {
  if (diff.kind === "loading") {
    return <Loading label="Loading changes" />;
  }
  if (diff.kind === "error") {
    return <Err message={diff.message} onRetry={onRetry} />;
  }
  const value = diff.value;
  const shown: { files: DiffFile[]; patch: string; truncated: boolean } = compareOn
    ? compared.kind === "ready"
      ? compared.value
      : { files: [], patch: "", truncated: false }
    : value;
  const sections = splitSections(shown.patch);
  const sectionByPath = new Map(sections.map((s, i) => [s.path, i]));
  return (
    <div class={x(ui.minW0, ui.flexCol, ui.gap4)}>
      <div class={`${x(ui.minW0, ui.flexCol, ui.gap1, ui.textSm2)}`} aria-label="Commit">
        <div class={x(ui.minW0, ui.flex, ui.itemsCenter, ui.gap2)}>
          <span class={x(ui.minW0, ui.flex1, ui.truncate, ui.fontMono)} title={value.commit.sha}>
            {shortSha(value.commit.sha)}
          </span>
          <CopyButton value={value.commit.sha} label="Copy full SHA" />
        </div>
        <p class={x(ui.m0, ui.minW0, ui.breakWords, ui.fontMedium)} title={value.commit.message}>
          {value.commit.message || "(no message)"}
        </p>
        <p
          class={x(ui.m0, ui.minW0, ui.truncate, ui.textXs, ui.opacity60)}
          title={`${value.commit.author} <${value.commit.email}> · ${when(value.commit.at * 1000)}`}
        >
          {value.commit.author} · {timeAgo(value.commit.at * 1000)}
        </p>
        <p
          class={x(ui.m0, ui.minW0, ui.truncate, ui.textXs, ui.opacity60)}
          title={
            value.parent
              ? `Diff vs parent ${value.parent}`
              : "Initial commit: diff vs the empty tree"
          }
        >
          {value.parent ? (
            <span>
              vs parent{" "}
              <button
                type="button"
                class={`${x(s.anchor)} ${x(ui.fontMono)}`}
                title={value.parent}
                onclick={() => onOpenVersion(value.parent as string)}
              >
                {shortSha(value.parent)}
              </button>
            </span>
          ) : (
            "Initial commit"
          )}
        </p>
      </div>
      {compareOn && (
        <div class={`${x(ui.minW0, ui.textSm2)}`} aria-label="Compare with live">
          {compared.kind === "loading" && (
            <div class={`${skeleton()} ${x(ui.wFull, s.skelMd)}`} aria-hidden="true" />
          )}
          {compared.kind === "error" && (
            <p class={`${x(ui.m0, ui.minW0, ui.breakWords, s.mb2)}`} role="alert">
              <span class={x(ui.dangerText)}>Couldn&apos;t compare: {compared.message}</span>
            </p>
          )}
          {compared.kind === "ready" && (
            <p
              class={x(ui.m0, ui.minW0, ui.breakWords)}
              title={`Diff ${compared.value.from} against live ${compared.value.to}`}
            >
              {compared.value.from === compared.value.to
                ? "This version is live — nothing differs."
                : `Diff against live (${shortSha(compared.value.to)}): ${compared.value.files.length} file(s).`}
            </p>
          )}
        </div>
      )}
      <div class={`${x(ui.minW0, ui.borderT, ui.hairline, s.pt3)}`} aria-label="Changed files">
        <h2
          class={x(ui.m0, ui.minW0, ui.textBase, ui.fontSemibold)}
          title={`${shown.files.length} changed files`}
        >
          Changed files <span class={x(ui.opacity60)}>({shown.files.length})</span>
        </h2>
        {shown.files.length === 0 ? (
          <p class={x(ui.m0, ui.minW0, ui.textSm, ui.opacity60)}>
            {compareOn ? "Still comparing…" : "No changes in this range."}
          </p>
        ) : (
          <ul class={`${x(s.changeList)} ${x(ui.minW0)}`}>
            {shown.files.map((f) => (
              <li key={f.path} class={`${x(s.changeRow)} ${x(ui.minW0)}`}>
                <span
                  class={`${statusBadge(f.status)} ${x(ui.shrink0)}`}
                  title={
                    f.status === "A"
                      ? "Added"
                      : f.status === "D"
                        ? "Deleted"
                        : f.status === "M"
                          ? "Modified"
                          : `Status ${f.status}`
                  }
                >
                  {f.status}
                </span>
                <a
                  class={`${x(s.anchor)} ${x(ui.minW0, ui.flex1, ui.truncate, ui.fontMono)}`}
                  href={`#code-diff-${sectionByPath.get(f.path.replace(/^[ab]\//, "")) ?? 0}`}
                  title={f.path}
                >
                  {f.path}
                </a>
                <span
                  class={x(ui.shrink0, ui.whitespaceNowrap, ui.fontMono, ui.textXs, ui.opacity60)}
                  title={`${f.added} added, ${f.removed} removed`}
                >
                  {f.binary ? "binary" : `+${f.added} −${f.removed}`}
                </span>
              </li>
            ))}
          </ul>
        )}
      </div>
      {sections.map((section, i) => (
        <div
          key={`${section.path}-${i}`}
          id={`code-diff-${i}`}
          class={`${x(ui.minW0, ui.borderT, ui.hairline, s.scrollMt, s.pt3)}`}
          aria-label={`Patch for ${section.path}`}
        >
          <h3
            class={x(ui.m0, ui.minW0, ui.truncate, ui.fontMono, ui.textSm, ui.fontSemibold)}
            title={section.path}
          >
            {section.path}
          </h3>
          <DiffSection path={section.path} lines={section.lines} />
        </div>
      ))}
      {shown.truncated && (
        <p class={`${alert()} ${x(ui.m0, ui.minW0, ui.textSm2)}`} role="note">
          <span class={x(ui.minW0, ui.breakWords)}>
            Patch cut at 64 KiB — the remaining files stay on the server.
          </span>
        </p>
      )}
    </div>
  );
}
