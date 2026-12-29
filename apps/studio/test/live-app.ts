/** What the suites with live projects share: a person signing in and an agent calling. */

import { randomBytes } from "node:crypto";

import type { JsonValue } from "areia/live";
import { Schema } from "effect";
import type { Page } from "playwright";
import { expect } from "vite-plus/test";

import type { ProjectStart } from "../server/projects.ts";

/** The agent secret the worker and a suite share. */
export const SECRET = "test-agent-secret-32-chars-minimum-ok";

export const signIn = async (base: string, page: Page): Promise<void> => {
  await page.goto(`${base}/auth/sign-in?next=/`);
  await page.waitForURL(`${base}/`, { timeout: 60_000 });
};

const Provisioned = Schema.Struct({ id: Schema.String });

const decodeProvisioned = Schema.decodeUnknownSync(Provisioned);

/**
 * A new project for the account signed in on `page`: blank (one empty
 * page) unless the suite names the example it asserts against.
 */
export const provision = async (
  base: string,
  page: Page,
  name: string,
  start: ProjectStart = "blank",
): Promise<string> => {
  // The browser holds the session; node reuses its cookies, so the
  // worker sees the same account the tabs signed in as.
  const jar = await page.context().cookies();
  const cookies = jar.map((cookie) => `${cookie.name}=${cookie.value}`).join("; ");

  const response = await fetch(`${base}/studio/projects`, {
    body: JSON.stringify({ name, start }),
    headers: { "content-type": "application/json", cookie: cookies },
    method: "POST",
  });

  if (!response.ok) {
    throw new Error(`provisioning ${name} answered ${response.status}`);
  }

  return decodeProvisioned(await response.json()).id;
};

const AgentAnswer = Schema.Union([
  Schema.Struct({ error: Schema.String }),
  Schema.Struct({ value: Schema.Unknown }),
]);

const decodeAgent = Schema.decodeUnknownSync(AgentAnswer);

export const agentCall = async (
  base: string,
  name: string,
  args: JsonValue,
): Promise<JsonValue> => {
  const response = await fetch(`${base}/agent`, {
    body: JSON.stringify({
      account_id: "acct-test-1",
      args,
      key: randomBytes(16).toString("hex"),
      name,
    }),
    headers: { authorization: `Bearer ${SECRET}`, "content-type": "application/json" },
    method: "POST",
  });

  expect(response.status).toBe(200);

  const decoded = decodeAgent(await response.json());

  if ("error" in decoded) {
    throw new Error(`agent ${name} refused: ${decoded.error}`);
  }

  // SAFETY: the agent endpoint answers JSON values; decodeAgent proved the shape.
  return decoded.value as JsonValue;
};
