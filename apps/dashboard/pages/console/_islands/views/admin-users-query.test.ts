// Query-builder unit tests for the admin Users directory view.
import { describe, expect, test } from "vite-plus/test";

import { adminUsersQuery } from "./admin-users-query.ts";

describe("adminUsersQuery", () => {
  test("empty params build no query string", () => {
    expect(adminUsersQuery({})).toBe("");
    expect(adminUsersQuery({ q: "", plan: "", status: "" })).toBe("");
  });

  test("sets only the filters given", () => {
    expect(adminUsersQuery({ q: "ana" })).toBe("?q=ana");
    expect(adminUsersQuery({ plan: "pro", status: "banned", created: "7d" })).toBe(
      "?plan=pro&status=banned&created=7d",
    );
  });

  test("sort rides alongside paging", () => {
    expect(adminUsersQuery({ sort: "active", order: "asc", limit: 50, before: "1:2" })).toBe(
      "?sort=active&order=asc&limit=50&before=1%3A2",
    );
  });
});
