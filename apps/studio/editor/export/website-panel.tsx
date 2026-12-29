/** The artboards that have an address, as a website: a ZIP, or live on Outer. */

import * as stylex from "@stylexjs/stylex";
import { AreiaError } from "areia/error";
import type { ProjectFiles } from "areia/project";
import type { Artboard } from "areia/stage";
import { websitePages } from "areia/website";
import type { WebsitePages } from "areia/website";
import { atom, watch } from "ilha";

import { OuterRefusalError, connect, disconnect, getOuter, publish } from "../outer/client.ts";
import type { OuterAccount } from "../outer/client.ts";
import { websiteZip } from "../outer/zip.ts";
import { ExportError } from "./errors.ts";
import { download, fileName, slugOf } from "./files.ts";
import { JobFooter } from "./job-footer.tsx";
import type { Action } from "./job-footer.tsx";
import { useJob } from "./job.ts";
import { styles } from "./styles.ts";

/** The pages there would be, or why there is no website yet. */
type Plan = WebsitePages | { readonly problem: string };

const planned = (artboards: readonly Artboard[]): Plan => {
  try {
    return websitePages(artboards);
  } catch (error) {
    return {
      problem:
        error instanceof AreiaError
          ? error.message
          : "These artboards do not make a website. Check their addresses and try again.",
    };
  }
};

/** Outer as this dialog knows it. */
type Connection =
  | { readonly state: "checking" }
  | { readonly state: "out" }
  | { readonly state: "in"; readonly account: OuterAccount }
  /** Publishing cannot work here; the ZIP still does. */
  | { readonly state: "unavailable"; readonly why: string };

/** The app this project was last published to, by its page address. */
const memory = (): string => `studio.publish:${window.location.pathname}`;

const remembered = (): string => {
  try {
    return window.localStorage.getItem(memory()) ?? "";
  } catch {
    return "";
  }
};

const remember = (slug: string): void => {
  try {
    window.localStorage.setItem(memory(), slug);
  } catch {
    // A private window forgets the choice.
  }
};

/** Errors from the builder and Outer are sentences already. */
const sentences = async <A,>(work: () => Promise<A>): Promise<A> => {
  try {
    return await work();
  } catch (error) {
    throw error instanceof AreiaError || error instanceof OuterRefusalError
      ? new ExportError(error.message, { cause: error })
      : error;
  }
};

export const WebsitePanel = ({
  artboards,
  blocked,
  files,
  onBusy,
}: {
  readonly artboards: readonly Artboard[];
  /** Why the website cannot be exported right now; the panel says so. */
  readonly blocked: string | null;
  readonly files: ProjectFiles;
  readonly onBusy: (busy: boolean) => void;
}) => {
  const job = useJob(onBusy, false);
  const outer = atom<Connection>({ state: "checking" }, { snapshot: false });
  /** The chosen app; empty makes a new one. */
  const target = atom("");
  const address = atom<string | null>(null);
  /** The app whose outside changes the last publish refused to replace. */
  const changed = atom<string | null>(null);

  const heard = (account: OuterAccount | null): void => {
    if (account === null) {
      outer.set({ state: "out" });

      return;
    }

    const last = remembered();
    target.set(account.apps.some(({ slug }) => slug === last) ? last : "");
    outer.set({ account, state: "in" });
  };

  /** Why publishing cannot work here, in Outer's words when it gave them. */
  const unreachable = (
    why = "Outer is not reachable right now. Download the ZIP, or try again later.",
  ): void => {
    outer.set({ state: "unavailable", why });
  };

  const refused = ({ message, name }: Error): void => {
    unreachable(name === "OuterRefusalError" ? message : undefined);
  };

  watch.once(({ signal }) => {
    getOuter(signal).then(heard, (error) => {
      if (!signal.aborted) {
        refused(error);
      }
    });
  });

  const plan = planned(artboards);

  if ("problem" in plan) {
    return (
      <p {...stylex.attrs(styles.note)} data-export-website="">
        {plan.problem}
      </p>
    );
  }

  if (blocked !== null) {
    return (
      <p {...stylex.attrs(styles.note)} data-export-website="" role="status">
        {blocked}
      </p>
    );
  }

  const front = plan.pages.find(({ path }) => path === "/")?.name ?? "website";
  const left = artboards.filter((board) => board.path === undefined).length;
  const connection = outer();
  const slug = target() === "" ? (address() ?? slugOf(front)) : target();

  const zip = (): void => {
    // The front page names the download.
    const name = fileName(front, "zip");

    void job.run(async ({ status }) => {
      status("Packing the website…");
      download(await sentences(() => websiteZip(files, artboards, name.slice(0, -4))), name);

      return { message: `Saved ${name}.` };
    });
  };

  const send = (account: OuterAccount, replace = false): void => {
    const isNew = target() === "";
    changed.set(null);

    void job.run(async ({ signal, status }) => {
      status("Preparing the website…");

      const request = publish({
        artboards,
        files,
        isNew,
        onPhase: (phase) => {
          if (phase === "sending") {
            status("Sending it to Outer…");

            return;
          }

          // The app holds the site now: the next publish updates it.
          remember(slug);

          if (isNew) {
            outer.set({
              account: { ...account, apps: [...account.apps, { slug, url: "" }] },
              state: "in",
            });
            target.set(slug);
          }

          status("Outer is building the site…");
        },
        replace,
        signal,
        slug,
      });

      const url = await sentences(async () => {
        try {
          return await request;
        } catch (error) {
          if (error instanceof OuterRefusalError && error.changed) {
            changed.set(slug);
          }

          throw error;
        }
      });

      return { link: url, message: "Published: " };
    });
  };

  // Each button keeps its place while the connection is checked, so an
  // answer never swaps the button under a press.
  let primary: Action = {
    disabled: connection.state !== "in" || slug === "",
    label: "Publish",
    onStart: () => {
      if (connection.state === "in") {
        send(connection.account);
      }
    },
  };

  if (connection.state === "out") {
    primary = {
      label: "Connect Outer",
      onStart: () => {
        connect().then(heard, refused);
      },
    };
  }

  return (
    <div {...stylex.attrs(styles.panel)} data-export-website="">
      <ul aria-label="Pages" {...stylex.attrs(styles.pages)}>
        {plan.pages.map(({ name, path }) => (
          <li key={path} {...stylex.attrs(styles.page)}>
            <span {...stylex.attrs(styles.address)}>{path}</span>
            <span {...stylex.attrs(styles.pageName)}>{name}</span>
          </li>
        ))}
      </ul>
      {plan.note === null ? null : <p {...stylex.attrs(styles.note)}>{plan.note}</p>}
      {left === 0 ? null : (
        <p {...stylex.attrs(styles.note)}>
          {left === 1
            ? "1 artboard without an address stays out."
            : `${String(left)} artboards without an address stay out.`}
        </p>
      )}
      {connection.state === "checking" ? (
        <p {...stylex.attrs(styles.note)}>Checking your Outer connection…</p>
      ) : null}
      {connection.state === "out" ? (
        <p {...stylex.attrs(styles.note)}>Connect Outer to put the website online.</p>
      ) : null}
      {connection.state === "unavailable" ? (
        <p {...stylex.attrs(styles.note)}>{connection.why}</p>
      ) : null}
      {connection.state === "in" ? (
        <>
          <label {...stylex.attrs(styles.field)}>
            Publish to
            <select
              {...stylex.attrs(styles.select)}
              name="app"
              onchange={(event) => target.set(event.currentTarget.value)}
              value={target()}
            >
              <option value="">A new app</option>
              {connection.account.apps.map((app) => (
                <option key={app.slug} value={app.slug}>
                  {app.slug}
                </option>
              ))}
            </select>
          </label>
          {target() === "" ? (
            <label {...stylex.attrs(styles.field)}>
              Address
              <span {...stylex.attrs(styles.domain)}>
                <input
                  {...stylex.attrs(styles.select)}
                  autocomplete="off"
                  name="address"
                  oninput={(event) => address.set(event.currentTarget.value.trim())}
                  spellcheck={false}
                  type="text"
                  value={slug}
                />
                .outer.now
              </span>
            </label>
          ) : null}
          <p {...stylex.attrs(styles.note)}>
            Signed in as {connection.account.email}.{" "}
            <button
              {...stylex.attrs(styles.textButton)}
              onclick={() => {
                void disconnect().then(() => outer.set({ state: "out" }));
              }}
              type="button"
            >
              Disconnect
            </button>
          </p>
        </>
      ) : null}
      <JobFooter
        confirm={
          connection.state === "in" && changed() === slug
            ? {
                label: `Replace my changes in ${slug}`,
                onStart: () => send(connection.account, true),
              }
            : null
        }
        job={job.state()}
        primary={primary}
        secondary={{ label: "Download ZIP", onStart: zip }}
      />
    </div>
  );
};
