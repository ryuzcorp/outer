/**
 * `/`: the project list with new, open, rename and delete, plus the
 * account and sign-out. A signed-out browser never renders this: the
 * loader sends it into the sign-in trip first. The editor's look (coatx
 * recipes and tokens, on the theme class the first-paint script sets
 * from `?theme=`, the stored choice, the system), down to phone widths.
 */
import { Schema } from "effect";
import * as stylex from "@stylexjs/stylex";
import { button } from "coatx/button";
import { input } from "coatx/input";
import { colors } from "coatx/tokens.stylex";
import { atom } from "ilha";

import type { HomeProps, ProjectStart } from "../server/projects.ts";

const styles = stylex.create({
  page: {
    backgroundColor: colors.background,
    boxSizing: "border-box",
    color: colors.foreground,
    display: "flex",
    justifyContent: "center",
    minHeight: "100vh",
    padding: "64px 16px",
  },
  column: { maxWidth: 640, width: "100%" },
  title: { fontSize: 28, fontWeight: 700, margin: "0 0 8px" },
  lede: {
    color: colors.mutedForeground,
    fontSize: 15,
    margin: "0 0 32px",
  },
  header: {
    alignItems: "center",
    display: "flex",
    gap: 12,
    justifyContent: "space-between",
    marginBottom: 24,
    "@media (max-width: 640px)": { alignItems: "stretch", flexDirection: "column" },
  },
  who: { alignItems: "center", display: "flex", gap: 12 },
  account: {
    color: colors.mutedForeground,
    fontSize: 14,
  },
  newcomer: { alignItems: "center", display: "flex", flexWrap: "wrap", gap: 8, marginBottom: 24 },
  quiet: {
    backgroundColor: "transparent",
    borderStyle: "none",
    color: colors.mutedForeground,
    cursor: "pointer",
    fontSize: 14,
    padding: "6px 8px",
    ":hover": { textDecoration: "underline" },
  },
  list: {
    display: "flex",
    flexDirection: "column",
    gap: 8,
    listStyle: "none",
    margin: 0,
    padding: 0,
  },
  row: {
    alignItems: "center",
    borderColor: colors.border,
    borderStyle: "solid",
    borderWidth: 1,
    borderRadius: 8,
    display: "flex",
    gap: 8,
    padding: "10px 12px",
  },
  opener: {
    color: "inherit",
    flexGrow: 1,
    minWidth: 0,
    textDecoration: "none",
    ":hover": { textDecoration: "underline" },
  },
  name: { fontSize: 15, fontWeight: 600 },
  changed: {
    color: colors.mutedForeground,
    fontSize: 13,
  },
  rename: { display: "flex", flexGrow: 1, gap: 8 },
  note: {
    color: colors.destructive,
    fontSize: 14,
    marginTop: 16,
  },
  empty: {
    color: colors.mutedForeground,
    fontSize: 15,
  },
});

/** "3h ago": last change in the list, from the row's timestamp. */
const ago = (at: number, now = Date.now()): string => {
  const minutes = Math.max(0, Math.round((now - at) / 60_000));

  if (minutes < 1) {
    return "just now";
  }

  if (minutes < 60) {
    return `${minutes}m ago`;
  }

  const hours = Math.round(minutes / 60);

  if (hours < 24) {
    return `${hours}h ago`;
  }

  const days = Math.round(hours / 24);

  if (days < 30) {
    return `${days}d ago`;
  }

  return new Date(at).toLocaleDateString();
};

/** The text of an input that fired, or empty for anything else. */
const valueOf = (event: Event): string =>
  event.currentTarget instanceof HTMLInputElement ? event.currentTarget.value : "";

const ErrorBody = Schema.Struct({ error: Schema.optional(Schema.String) });

const decodeError = Schema.decodeUnknownSync(ErrorBody);

const ProjectAnswer = Schema.Struct({
  id: Schema.String,
  name: Schema.String,
  updatedAt: Schema.Number,
});

const decodeProject = Schema.decodeUnknownSync(ProjectAnswer);

interface ProjectRow {
  readonly id: string;
  readonly name: string;
  readonly updatedAt: number;
}

const ProjectList = ({ account, initial }: { account: string; initial: readonly ProjectRow[] }) => {
  const projects = atom<readonly ProjectRow[]>([...initial]);
  const draft = atom("");
  const editing = atom<string | null>(null);
  const confirming = atom<string | null>(null);
  const renameDraft = atom("");
  const note = atom("");

  const fail = async (response: Response, fallback: string): Promise<void> => {
    let decoded: typeof ErrorBody.Type;

    try {
      decoded = decodeError(await response.json());
    } catch {
      decoded = {};
    }

    const { error } = decoded;
    note.set(error ?? fallback);
  };

  const create = async (start: ProjectStart): Promise<void> => {
    const name = draft().trim();

    if (name === "") {
      return;
    }

    const response = await fetch("/studio/projects", {
      body: JSON.stringify({ name, start }),
      headers: { "Content-Type": "application/json" },
      method: "POST",
    });

    if (!response.ok) {
      await fail(response, "The project was not created.");

      return;
    }

    let created: { id: string };

    try {
      created = decodeProject(await response.json());
    } catch {
      note.set("The project was not created.");

      return;
    }

    window.location.href = `/p/${created.id}`;
  };

  const remove = async (id: string): Promise<void> => {
    const response = await fetch(`/studio/projects/${id}`, { method: "DELETE" });

    confirming.set(null);

    if (!response.ok) {
      await fail(response, "The project was not deleted.");

      return;
    }

    projects.set(projects().filter((project) => project.id !== id));
  };

  const saveRename = async (id: string): Promise<void> => {
    const name = renameDraft().trim();

    if (name === "") {
      editing.set(null);

      return;
    }

    const response = await fetch(`/studio/projects/${id}`, {
      body: JSON.stringify({ name }),
      headers: { "Content-Type": "application/json" },
      method: "PATCH",
    });

    if (!response.ok) {
      await fail(response, "The project was not renamed.");

      return;
    }

    let renamed: ProjectRow;

    try {
      renamed = decodeProject(await response.json());
    } catch {
      note.set("The project was not renamed.");

      return;
    }

    projects.set(projects().map((project) => (project.id === id ? renamed : project)));
    editing.set(null);
  };

  const startRename = (project: ProjectRow): void => {
    editing.set(project.id);
    renameDraft.set(project.name);
    note.set("");
  };

  return (
    <main {...stylex.attrs(styles.page)}>
      <div {...stylex.attrs(styles.column)}>
        <div {...stylex.attrs(styles.header)}>
          <h1 {...stylex.attrs(styles.title)}>Projects</h1>
          <div {...stylex.attrs(styles.who)}>
            <span {...stylex.attrs(styles.account)}>{account}</span>
            <form action="/auth/sign-out" method="post">
              <button {...stylex.attrs(styles.quiet)} type="submit">
                Sign out of Outer
              </button>
            </form>
          </div>
        </div>
        <div {...stylex.attrs(styles.newcomer)}>
          <input
            aria-label="New project name"
            class={input()}
            onchange={(event: Event) => draft.set(valueOf(event))}
            onkeydown={(event: KeyboardEvent) => {
              if (event.key === "Enter") {
                // `change` fires on blur, after this: sync the draft from
                // the field itself, or Enter would create with last blur's name.
                draft.set(event.target instanceof HTMLInputElement ? event.target.value : "");
                void create("blank");
              }
            }}
            placeholder="A new project name"
            value={draft()}
          />
          <button
            class={button()}
            onclick={() => {
              void create("blank");
            }}
            type="button"
          >
            New project
          </button>
          <button
            {...stylex.attrs(styles.quiet)}
            onclick={() => {
              void create("example");
            }}
            type="button"
          >
            Start from the example
          </button>
        </div>
        {projects().length === 0 ? (
          <p {...stylex.attrs(styles.empty)}>No projects yet. Name one above to begin.</p>
        ) : (
          <ul {...stylex.attrs(styles.list)}>
            {projects().map((project) => (
              <li key={project.id} {...stylex.attrs(styles.row)}>
                {editing() === project.id ? (
                  <span {...stylex.attrs(styles.rename)}>
                    <input
                      aria-label="Project name"
                      class={input()}
                      onchange={(event: Event) => renameDraft.set(valueOf(event))}
                      value={renameDraft()}
                    />
                    <button
                      class={button({ size: "sm" })}
                      onclick={() => {
                        void saveRename(project.id);
                      }}
                      type="button"
                    >
                      Save
                    </button>
                    <button
                      {...stylex.attrs(styles.quiet)}
                      onclick={() => editing.set(null)}
                      type="button"
                    >
                      Cancel
                    </button>
                  </span>
                ) : (
                  <a {...stylex.attrs(styles.opener)} href={`/p/${project.id}`}>
                    <span {...stylex.attrs(styles.name)}>{project.name}</span>{" "}
                    <span {...stylex.attrs(styles.changed)}>· {ago(project.updatedAt)}</span>
                  </a>
                )}
                {editing() === project.id || confirming() === project.id ? null : (
                  <span>
                    <button
                      {...stylex.attrs(styles.quiet)}
                      onclick={() => startRename(project)}
                      type="button"
                    >
                      Rename
                    </button>{" "}
                    <button
                      {...stylex.attrs(styles.quiet)}
                      onclick={() => confirming.set(project.id)}
                      type="button"
                    >
                      Delete
                    </button>
                  </span>
                )}
                {confirming() === project.id ? (
                  <span>
                    <button
                      class={button({ size: "sm", variant: "destructive" })}
                      onclick={() => {
                        void remove(project.id);
                      }}
                      type="button"
                    >
                      Delete {project.name}?
                    </button>{" "}
                    <button
                      {...stylex.attrs(styles.quiet)}
                      onclick={() => confirming.set(null)}
                      type="button"
                    >
                      Keep
                    </button>
                  </span>
                ) : null}
              </li>
            ))}
          </ul>
        )}
        {note() === "" ? null : (
          <p role="alert" {...stylex.attrs(styles.note)}>
            {note()}
          </p>
        )}
      </div>
    </main>
  );
};

const Home = (props: HomeProps) => (
  <ProjectList account={props.account.displayName} initial={props.projects} />
);

export default Home;
