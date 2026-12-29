// Uptime pager for outer.now (L-24).
//
// A one-minute cron probes the same three endpoints as
// .github/workflows/uptime.yml (GitHub throttles that schedule to a few runs
// a day, so it can't page). After two failed checks in a row the operator
// gets one "down" email, then one "back up" email on the first passing check.
// The state lives in a single Durable Object, so overlapping cron runs can't
// double-send. A failed send leaves the state unchanged and retries on the
// next check. The second copy of customer data (deploy/backup) is watched the
// same way: each run stamps an object in the backup bucket.

import { DurableObject } from "cloudflare:workers";

const FAILS_TO_ALERT = 2;
const TIMEOUT_MS = 20_000;
const HOUR_MS = 3_600_000;
const INITIALIZE = JSON.stringify({
  jsonrpc: "2.0",
  id: 1,
  method: "initialize",
  params: {
    protocolVersion: "2025-11-25",
    capabilities: {},
    clientInfo: { name: "outer-uptime", version: "1" },
  },
});

/** One probe: `null` when it passes, else a one-line reason. */
async function probe(name, url, init, accepts) {
  try {
    const res = await fetch(url, {
      ...init,
      signal: AbortSignal.timeout(TIMEOUT_MS),
    });
    const body = await res.text();
    if (!res.ok) {
      return `${name}: HTTP ${res.status}`;
    }
    if (!accepts(body)) {
      return `${name}: unexpected body ${JSON.stringify(body.slice(0, 120))}`;
    }
    return null;
  } catch (error) {
    if (error?.name === "TimeoutError") {
      return `${name}: no answer within ${TIMEOUT_MS / 1000} s`;
    }
    return `${name}: ${error?.message ?? String(error)}`;
  }
}

async function failedProbes(base) {
  const results = await Promise.all([
    probe("/health", `${base}/health`, {}, (body) => body.trim() === "ok"),
    probe("/ready", `${base}/ready`, {}, (body) => /"ok":\s*true/.test(body)),
    probe(
      "MCP initialize",
      `${base}/mcp`,
      {
        method: "POST",
        headers: {
          "content-type": "application/json",
          accept: "application/json, text/event-stream",
        },
        body: INITIALIZE,
      },
      (body) => body.includes('"protocolVersion"'),
    ),
  ]);
  return results.filter((reason) => reason !== null);
}

/** One line when the backup last stamped `key` more than `hours` ago. */
async function staleStamp(bucket, key, hours) {
  try {
    const stamp = await bucket.head(key);
    if (stamp && Date.now() - stamp.uploaded.getTime() < hours * HOUR_MS) {
      return null;
    }
    return `${key}: ${stamp ? `last written ${iso(stamp.uploaded.getTime())}` : "missing"}`;
  } catch (error) {
    return `${key}: ${error?.message ?? String(error)}`;
  }
}

async function staleBackup(bucket) {
  const results = await Promise.all([
    staleStamp(bucket, "status/snapshot", 3),
    staleStamp(bucket, "status/checked", 36),
  ]);
  return results.filter((reason) => reason !== null);
}

const iso = (ms) => new Date(ms).toISOString().replace(".000Z", "Z");
const minutes = (ms) => `${Math.max(1, Math.round(ms / 60_000))} min`;

export class Monitor extends DurableObject {
  async check() {
    const { BASE_URL, BACKUP_BUCKET } = this.env;
    const host = new URL(BASE_URL).host;
    const [site, backup] = await Promise.all([failedProbes(BASE_URL), staleBackup(BACKUP_BUCKET)]);
    await this.watch("state", site, {
      down: `${host} is down`,
      up: `${host} is back up`,
      hint: "ssh outer-vps 'docker ps; docker logs --since 10m outer-outer-1'",
    });
    await this.watch("backup", backup, {
      down: `${host}: the backup has stopped`,
      up: `${host}: the backup works again`,
      hint: "ssh outer-vps 'journalctl -u outer-backup -u outer-backup-daily -n 100'",
    });
    return [...site, ...backup];
  }

  // Mails once when `failures` is not empty for FAILS_TO_ALERT checks in a
  // row, and once when it is empty again.
  async watch(key, failures, { down, up, hint }) {
    const now = Date.now();
    const state = (await this.ctx.storage.get(key)) ?? { down: false, fails: 0, since: 0 };

    if (failures.length === 0) {
      if (state.down) {
        await this.send(
          up,
          `Every check passes again after ${minutes(now - state.since)}.\n\nFirst failure: ${iso(state.since)}\nRecovered: ${iso(now)}\n`,
        );
      }
      await this.ctx.storage.put(key, { down: false, fails: 0, since: 0 });
      return;
    }

    const next = { down: state.down, fails: state.fails + 1, since: state.since || now };
    if (!state.down && next.fails >= FAILS_TO_ALERT) {
      await this.send(
        down,
        `${next.fails} checks in a row failed, the first at ${iso(next.since)}:\n\n${failures.map((f) => `- ${f}`).join("\n")}\n\nStart with: ${hint}\nYou'll get one more email when it recovers.\n`,
      );
      next.down = true;
    }
    await this.ctx.storage.put(key, next);
  }

  async send(subject, text) {
    const { messageId } = await this.env.EMAIL.send({
      to: this.env.ALERT_TO,
      from: { email: this.env.ALERT_FROM, name: "Outer uptime" },
      subject,
      text,
    });
    console.log(JSON.stringify({ sent: subject, messageId }));
  }
}

export default {
  async scheduled(_controller, env) {
    const monitor = env.MONITOR.get(env.MONITOR.idFromName("outer"));
    const failures = await monitor.check();
    if (failures.length > 0) {
      console.log(JSON.stringify({ failures }));
    }
  },
};
