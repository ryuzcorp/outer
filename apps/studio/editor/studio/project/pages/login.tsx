import * as stylex from "@stylexjs/stylex";

import { Button, Card, h2, page } from "../ui.tsx";

const styles = stylex.create({
  center: {
    alignItems: "center",
    display: "flex",
    justifyContent: "center",
    minHeight: "100vh",
  },
  form: { marginTop: 24 },
  input: {
    borderColor: "#cbd5e1",
    borderRadius: 8,
    borderStyle: "solid",
    borderWidth: 1,
    boxSizing: "border-box",
    fontSize: 15,
    marginTop: 8,
    padding: "12px 14px",
    width: "100%",
  },
  label: { color: "#334155", fontSize: 13, fontWeight: 600 },
  narrow: { width: 380 },
  sub: { color: "#64748b", fontSize: 14, marginTop: 8 },
});

export default function Login() {
  return (
    <div {...stylex.attrs(page)}>
      <div {...stylex.attrs(styles.center)}>
        <div {...stylex.attrs(styles.narrow)}>
          <h2 {...stylex.attrs(h2)}>Welcome back aboard</h2>
          <p {...stylex.attrs(styles.sub)}>Sign in to see your fleet.</p>
          <Card>
            <div {...stylex.attrs(styles.form)}>
              <label {...stylex.attrs(styles.label)}>
                Email
                <input {...stylex.attrs(styles.input)} type="email" />
              </label>
            </div>
            <div {...stylex.attrs(styles.form)}>
              <label {...stylex.attrs(styles.label)}>
                Password
                <input {...stylex.attrs(styles.input)} type="password" />
              </label>
            </div>
            <div style={{ marginTop: 24 }}>
              <Button>Sign in</Button>
            </div>
          </Card>
        </div>
      </div>
    </div>
  );
}
