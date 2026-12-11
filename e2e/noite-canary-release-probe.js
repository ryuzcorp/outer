// Hosted canary release probe: runs once per deploy as the tenant release
// command, with the scoped store credentials Noite mints for this project
// (stack spec §4.4, Scoped credentials). It proves the actual issued key
// round-trips its own prefix and is not the store's root key.
//
// The canary stages this file into a copy of e2e/noite-data-fixture, so the
// shared contract fixture is unchanged. It prints no key, prefix-owned value
// or response body: one status line the host asserts on.
import { createHash, createHmac } from "node:crypto";

const endpoint = (process.env.S3_ENDPOINT ?? "").replace(/\/+$/u, "");
const bucket = process.env.NOITE_S3_BUCKET ?? "";
const region = process.env.AWS_REGION ?? "us-east-1";
const access = process.env.AWS_ACCESS_KEY_ID ?? "";
const secret = process.env.AWS_SECRET_ACCESS_KEY ?? "";
const prefix = (process.env.NOITE_APP_PREFIX ?? "").replace(/\/+$/u, "");

function fail(reason) {
  console.log(`canary-release: failed ${reason}`);
  process.exit(1);
}

if (!endpoint || !bucket || !access || !secret) {
  fail("missing-store-env");
}
if (!prefix.startsWith("fleets/")) {
  fail("missing-app-prefix");
}

const sha256hex = (data) => createHash("sha256").update(data).digest("hex");
const hmac = (key, data) => createHmac("sha256", key).update(data).digest();
const { host } = new URL(endpoint);

function sign(method, uri, query, payloadHash, amz, stamp) {
  const canonical = [
    method,
    uri,
    query,
    `host:${host}\nx-amz-date:${amz}\n`,
    "host;x-amz-date",
    payloadHash,
  ].join("\n");
  const scope = `${stamp}/${region}/s3/aws4_request`;
  const signing = hmac(
    hmac(hmac(hmac(`AWS4${secret}`, stamp), region), "s3"),
    "aws4_request"
  );
  const signature = hmac(
    signing,
    `AWS4-HMAC-SHA256\n${amz}\n${scope}\n${sha256hex(canonical)}`
  ).toString("hex");
  return `AWS4-HMAC-SHA256 Credential=${access}/${scope}, SignedHeaders=host;x-amz-date, Signature=${signature}`;
}

async function s3(method, uri, query = "", body = "") {
  const payloadHash = sha256hex(body);
  const now = new Date();
  const amz = `${now.toISOString().replaceAll(/[-:.]/gu, "").slice(0, 15)}Z`;
  const stamp = amz.slice(0, 8);
  const url = `${endpoint}${uri}${query ? `?${query}` : ""}`;
  const options = {
    headers: {
      authorization: sign(method, uri, query, payloadHash, amz, stamp),
      "x-amz-content-sha256": payloadHash,
      "x-amz-date": amz,
    },
    method,
  };
  if (method === "PUT") {
    options.body = body;
  }
  const res = await fetch(url, options);
  const text = await res.text();
  return { status: res.status, text };
}

// Positive: the issued key creates, reads and deletes only under its own
// prefix. Any non-success fails the deploy, so the canary cannot pass on a
// skipped or fallback credential.
const marker = `canary-${Date.now()}`;
const own = `${prefix}/canary-release.txt`;
const put = await s3("PUT", `/${bucket}/${own}`, "", marker);
if (put.status !== 200) {
  fail(`own-put-${put.status}`);
}
const get = await s3("GET", `/${bucket}/${own}`);
if (get.status !== 200 || get.text !== marker) {
  fail(`own-get-${get.status}`);
}
const del = await s3("DELETE", `/${bucket}/${own}`);
if (del.status !== 204 && del.status !== 200) {
  fail(`own-delete-${del.status}`);
}

// The scope gate: a root key can list the bucket root; this issued key must
// not. 403 is the only pass; a 200 means the fleet is running on root
// credentials, and a transport/other status is never containment.
const rootList = await s3("GET", `/${bucket}/`, "list-type=2");
if (rootList.status !== 403) {
  fail(`root-list-${rootList.status}`);
}

console.log(
  `canary-release: prefix=${prefix} own-roundtrip=ok root-list=denied`
);
