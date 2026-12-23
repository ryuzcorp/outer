import * as stylex from "@stylexjs/stylex";

import { Avatar, Footer, Nav, h1, page, row } from "../ui.tsx";

const styles = stylex.create({
  article: { margin: "0 auto", maxWidth: 680, padding: "40px 24px" },
  byline: { alignItems: "center", display: "flex", gap: 12, marginTop: 24 },
  caption: { color: "#64748b", fontSize: 13, marginTop: 8 },
  figure: {
    backgroundImage: "linear-gradient(135deg, #0ea5e9, #4f46e5 60%, #0f172a)",
    borderRadius: 12,
    height: 320,
    margin: "32px 0 0",
  },
  figureB: {
    backgroundImage: "linear-gradient(135deg, #f59e0b, #ef4444 60%, #7c2d12)",
    borderRadius: 12,
    height: 320,
    margin: "32px 0 0",
  },
  h: { color: "#0f172a", fontSize: 26, fontWeight: 700, margin: "40px 0 0" },
  meta: { color: "#64748b", fontSize: 13 },
  p: { color: "#1e293b", fontSize: 17, lineHeight: 1.75, margin: "20px 0 0" },
  pull: {
    borderColor: "#4f46e5",
    borderLeftStyle: "solid",
    borderLeftWidth: 4,
    color: "#0f172a",
    fontSize: 22,
    fontStyle: "italic",
    lineHeight: 1.5,
    margin: "32px 0 0",
    paddingLeft: 20,
  },
});

const paragraphs = [
  "The ferry from Bodø leaves at seven, and for four months of the year it leaves in the dark. That is when our customers notice deploys most: a ticket machine that must work before sunrise, a fish counter that cannot wait for the standup.",
  "So we changed how we ship. Every merge to main builds in the open, rolls to one boat first, and only then to the fleet. The engineers call it the pilot boat. The customers call it nothing at all, which is the point.",
  "Latency fell by a third, but the number we quote in the hallway is different: eleven minutes. That is the median wait for a human answer at three in the morning, when the northern lights are out and the invoice run is stuck.",
  "None of this required a rewrite. It required watching the ferry timetable and admitting that our deploy window was everyone else's working day. Small boats turn fastest.",
  "This winter we are opening two more regions, both powered like the first ones: quietly, on hardware we can point at from the office window. If you run something the coast depends on, come and talk to us before the dark sets in.",
];

export default function BlogPost() {
  return (
    <div {...stylex.attrs(page)}>
      <Nav />
      <article {...stylex.attrs(styles.article)}>
        <p {...stylex.attrs(styles.meta)}>Field notes · 9 min · 12 December</p>
        <h1 {...stylex.attrs(h1)}>What the 7 AM ferry taught us about deploys</h1>
        <div {...stylex.attrs(styles.byline)}>
          <div {...stylex.attrs(row)} style={{ alignItems: "center" }}>
            <Avatar color="#4f46e5" name="Liv Hagen" />
            <span {...stylex.attrs(styles.meta)}>Liv Hagen, infrastructure</span>
          </div>
        </div>
        <p {...stylex.attrs(styles.p)}>{paragraphs[0]}</p>
        <div {...stylex.attrs(styles.figure)} />
        <p {...stylex.attrs(styles.caption)}>The pilot boat: one region first, then the fleet.</p>
        <h2 {...stylex.attrs(styles.h)}>Ship to one boat first</h2>
        <p {...stylex.attrs(styles.p)}>{paragraphs[1]}</p>
        <p {...stylex.attrs(styles.p)}>{paragraphs[2]}</p>
        <blockquote {...stylex.attrs(styles.pull)}>
          Small boats turn fastest. Our deploy window was everyone else's working day.
        </blockquote>
        <p {...stylex.attrs(styles.p)}>{paragraphs[3]}</p>
        <div {...stylex.attrs(styles.figureB)} />
        <p {...stylex.attrs(styles.caption)}>December light over the new region sites.</p>
        <p {...stylex.attrs(styles.p)}>{paragraphs[4]}</p>
      </article>
      <Footer />
    </div>
  );
}
