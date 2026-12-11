#!/usr/bin/env bash
# Provision and deploy the hosted Noite data fixture for the live contract
# job (stack spec §4.7). Fails loudly on any step: the job sets
# OUTER_NOITE_DATA_REQUIRED, so a skip would hide a broken adapter.
#
# Usage: e2e/noite-data-seed.sh API_BASE GRANT_FILE FIXTURE_DIR
# Prints two lines for $GITHUB_ENV:
#   OUTER_NOITE_DATA_PROJECT=<project id>
#   OUTER_NOITE_DATA_SLUG=<slug>
# Never prints the bearer.
#
# Opt-in: NOITE_SEED_REPORT_FILE=<path> also records the project id, slug,
# deployment id and every minted grant id as JSON (mode 0600), so a cleanup
# path can revoke exactly what this run created. It never contains a bearer.
# Unset keeps the existing two-line stdout contract.
set -euo pipefail

api="${1:?usage: e2e/noite-data-seed.sh API_BASE GRANT_FILE FIXTURE_DIR}"
grant_file="${2:?usage: e2e/noite-data-seed.sh API_BASE GRANT_FILE FIXTURE_DIR}"
fixture="${3:?usage: e2e/noite-data-seed.sh API_BASE GRANT_FILE FIXTURE_DIR}"
[ -r "$grant_file" ] || { echo "noite-data-seed: unreadable grant file" >&2; exit 1; }
[ -d "$fixture" ] || { echo "noite-data-seed: missing fixture dir $fixture" >&2; exit 1; }

python3 - "$api" "$grant_file" "$fixture" <<'PY'
import json
import os
import sys
import time
import urllib.error
import urllib.request

api, grant_file, fixture = sys.argv[1], sys.argv[2], sys.argv[3]
api = api.rstrip("/")
bearer = open(grant_file, encoding="utf-8").read().strip()
if not bearer:
    sys.exit("noite-data-seed: empty grant file")
slug = f"outer-data-{int(time.time())}"

# Opt-in cleanup report: ids only, never a bearer. Written after each step
# so a failed run can still find and revoke what it created.
report_file = os.environ.get("NOITE_SEED_REPORT_FILE", "").strip()
report = {"slug": slug}


def write_report():
    if not report_file:
        return
    tmp = f"{report_file}.tmp"
    fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    with os.fdopen(fd, "w", encoding="utf-8") as handle:
        json.dump(report, handle, indent=2, sort_keys=True)
        handle.write("\n")
    os.replace(tmp, report_file)


def record_grant(grant, scopes, label):
    # POST /v2/grants serializes `MintedGrant` as camelCase (`grantId`);
    # the admin CLI's JSON uses snake_case. Accept both so a pinned API
    # rename cannot fail after the grant (and its bearer) was issued.
    grant_id = grant.get("grant_id") or grant.get("grantId")
    if not grant_id:
        sys.exit(
            "noite-data-seed: POST /v2/grants -> HTTP 201 without a grant id "
            f"(keys: {sorted(grant)})"
        )
    report.setdefault("grants", []).append(
        {"grant_id": grant_id, "scopes": scopes, "label": label}
    )
    write_report()


def call(method, path, token, body=None, timeout=60):
    data = None if body is None else json.dumps(body).encode()
    req = urllib.request.Request(
        f"{api}{path}",
        data=data,
        method=method,
        headers={
            "Authorization": f"Bearer {token}",
            "content-type": "application/json",
        },
    )
    try:
        with urllib.request.urlopen(req, timeout=timeout) as res:
            raw = res.read()
            return res.status, (json.loads(raw) if raw else None)
    except urllib.error.HTTPError as err:
        # Typed diagnostics only: endpoint, status and reason. Never echo a
        # response body (a grant mint body carries the bearer once).
        err.read()
        sys.exit(f"noite-data-seed: {method} {path} -> HTTP {err.code} {err.reason}")


_, project = call(
    "POST",
    "/v2/projects",
    bearer,
    {"slug": slug, "name": slug, "idempotencyKey": f"data-seed-{slug}"},
)
project_id = project["id"]
report["project_id"] = project_id
write_report()

# Commits and deploys need a minted project:deploy grant; the service
# principal itself is scoped to instance operations only.
_, grant = call(
    "POST",
    "/v2/grants",
    bearer,
    {
        "projectId": project_id,
        "scopes": ["project:deploy"],
        "ttlSecs": 900,
        "label": "ci:data-seed",
    },
)
record_grant(grant, ["project:deploy"], "ci:data-seed")
deploy_token = grant["bearer"]

puts = []
for root, _dirs, files in os.walk(fixture):
    for name in sorted(files):
        path = os.path.join(root, name)
        rel = os.path.relpath(path, fixture)
        with open(path, encoding="utf-8") as handle:
            puts.append({"path": rel, "content": handle.read()})
if not puts:
    sys.exit("noite-data-seed: fixture has no files")

status, commit = call(
    "POST",
    f"/v2/projects/{project_id}/commits",
    deploy_token,
    {
        "message": "seed hosted data fixture",
        "author": {"name": "Outer CI", "email": "ci@outer.test"},
        "puts": puts,
        "idempotencyKey": f"data-seed-commit-{slug}",
    },
)
sha = commit["sha"]

_, deploy = call(
    "POST",
    f"/v2/projects/{project_id}/deployments",
    deploy_token,
    {"sha": sha, "idempotencyKey": f"data-seed-deploy-{slug}"},
)
deploy_id = deploy["id"]
report["deploy_id"] = deploy_id
write_report()

# Status polling needs project:read (the deploy route is project:deploy).
_, read_grant = call(
    "POST",
    "/v2/grants",
    bearer,
    {
        "projectId": project_id,
        "scopes": ["project:read"],
        "ttlSecs": 900,
        "label": "ci:data-seed-status",
    },
)
read_token = read_grant["bearer"]
record_grant(read_grant, ["project:read"], "ci:data-seed-status")
ok = {"serving", "succeeded", "active", "live"}
bad = {"failed", "cancelled", "error"}
deadline = time.time() + 600
seen = None
while time.time() < deadline:
    _, row = call(
        "GET",
        f"/v2/projects/{project_id}/deployments/{deploy_id}",
        read_token,
    )
    status = row.get("status")
    if status != seen:
        print(f"noite-data-seed: deploy {status}", file=sys.stderr)
        seen = status
    if status in ok:
        break
    if status in bad:
        _, log = call(
            "GET",
            f"/v2/projects/{project_id}/deployments/{deploy_id}/log",
            read_token,
        )
        print(json.dumps(log)[-4000:], file=sys.stderr)
        sys.exit(f"noite-data-seed: deploy {status}")
    time.sleep(5)
else:
    sys.exit("noite-data-seed: deploy did not reach serving within 600s")

# Fail before the tests if the deployed config does not expose the binding
# they drive (a build that dropped d1_databases must not look like a skip).
_, data_grant = call(
    "POST",
    "/v2/grants",
    bearer,
    {
        "projectId": project_id,
        "scopes": ["project:data:read"],
        "ttlSecs": 900,
        "label": "ci:data-seed-check",
    },
)
record_grant(data_grant, ["project:data:read"], "ci:data-seed-check")
_, databases = call(
    "GET",
    f"/v2/projects/{project_id}/data/d1",
    data_grant["bearer"],
)
names = databases.get("databases", [])
if "demo" not in names:
    sys.exit(f"noite-data-seed: deployed project lacks D1 demo (got {names})")

print(f"OUTER_NOITE_DATA_PROJECT={project_id}")
print(f"OUTER_NOITE_DATA_SLUG={slug}")
PY
