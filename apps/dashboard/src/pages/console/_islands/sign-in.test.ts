// A visitor who follows a tagged console link is signed out, so the console's
// first request answers 401 and redirects to sign-in. The attribution must
// reach the sign-in form's own query, or the new account records no source.
import { describe, expect, test } from "vite-plus/test";

import { signInHref } from "./sign-in.ts";

describe("signInHref", () => {
  test("hands the attribution to the sign-in form and comes back here", () => {
    const search =
      "?utm_source=x&utm_medium=post&utm_campaign=launch&ref=hn&src_ref=news.example&src_lang=pl";
    const url = new URL(signInHref({ pathname: "/console", search }), "https://outer.now");
    expect(url.pathname).toBe("/console/sign-in");
    expect(url.searchParams.get("utm_source")).toBe("x");
    expect(url.searchParams.get("utm_medium")).toBe("post");
    expect(url.searchParams.get("utm_campaign")).toBe("launch");
    expect(url.searchParams.get("ref")).toBe("hn");
    expect(url.searchParams.get("src_ref")).toBe("news.example");
    expect(url.searchParams.get("src_lang")).toBe("pl");
    expect(url.searchParams.get("next")).toBe(`/console${search}`);
  });

  test("keeps other params only inside next", () => {
    const params = new URL(
      signInHref({ pathname: "/console", search: "?t=account&upgrade=1&code=ABC" }),
      "https://outer.now",
    ).searchParams;
    expect(params.get("next")).toBe("/console?t=account&upgrade=1&code=ABC");
    expect(params.get("code")).toBeNull();
    expect(params.get("upgrade")).toBeNull();
  });
});
