import * as stylex from "@stylexjs/stylex";

import { Card, Footer, Nav, h2, page } from "../ui.tsx";

const styles = stylex.create({
  body: { display: "flex", gap: 32, padding: "40px 48px" },
  item: { color: "#334155", fontSize: 14, lineHeight: 2.2 },
  main: { flexGrow: 1 },
  p: { color: "#334155", fontSize: 15, lineHeight: 1.7 },
  pre: {
    backgroundColor: "#0f172a",
    borderRadius: 8,
    color: "#e2e8f0",
    fontSize: 13,
    overflowX: "auto",
    padding: 16,
  },
  side: { width: 220 },
});

export default function Docs() {
  return (
    <div {...stylex.attrs(page)}>
      <Nav />
      <div {...stylex.attrs(styles.body)}>
        <aside {...stylex.attrs(styles.side)}>
          <Card>
            <div {...stylex.attrs(styles.item)}>Quickstart</div>
            <div {...stylex.attrs(styles.item)}>Deploys</div>
            <div {...stylex.attrs(styles.item)}>Regions</div>
            <div {...stylex.attrs(styles.item)}>Invoicing</div>
            <div {...stylex.attrs(styles.item)}>API reference</div>
          </Card>
        </aside>
        <main {...stylex.attrs(styles.main)}>
          <h2 {...stylex.attrs(h2)}>Quickstart: first deploy in five minutes</h2>
          <p {...stylex.attrs(styles.p)}>
            Install the command line, sign in with your Outer account, and push the sample project.
            The pilot boat pattern is on by default: your first region serves production while the
            rest watch.
          </p>
          <pre {...stylex.attrs(styles.pre)}>
            {`npm i -g northwind\nnorthwind login\nnorthwind init sample\nnorthwind deploy`}
          </pre>
          <p {...stylex.attrs(styles.p)}>
            Rollbacks keep the last three builds warm. If the ferry is late, your deploy does not
            have to be.
          </p>
        </main>
      </div>
      <Footer />
    </div>
  );
}
