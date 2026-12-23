#!/usr/bin/env bash
# studio_exec runner end-to-end: start the compose `runner` service's image
# with its flags on its address, then drive one script over the socket: a
# good run in both forms, parallel calls, a refused fetch, an endless loop,
# a memory bomb followed by a good run, a wrong name, and a close mid-run.
# Image, flags and address come from deploy/compose.yaml (never copied).
# Needs docker only; no network beyond the container's own jail.
set -euo pipefail
ROOT="$(git rev-parse --show-toplevel)"
cd "$ROOT"

COMPOSE="deploy/compose.yaml"
RUNNER_SECTION="$(awk '/^  runner:/{inside=1; next} /^  [a-z-]+:/{inside=0} inside' "$COMPOSE")"
IMAGE="$(printf '%s\n' "$RUNNER_SECTION" | grep -m1 'image:' | awk '{print $2}')"
IP="$(printf '%s\n' "$RUNNER_SECTION" | grep -m1 'ipv4_address:' | awk '{print $2}')"
COMMAND="$(grep -m1 '^ *command:' "$COMPOSE" | sed 's/^ *command: \[//; s/\]$//; s/", */ /g; s/"//g')"
SUBNET="$(grep -m1 'subnet:' "$COMPOSE" | awk '{print $3}')"
[[ -n "$IMAGE" && -n "$IP" && -n "$COMMAND" && -n "$SUBNET" ]] || {
  echo "e2e/runner.sh: could not read the runner service from $COMPOSE" >&2
  exit 1
}

NET="e2e-runner-$RANDOM"
NAME="e2e-runner-$RANDOM"
cleanup() {
  docker rm -f "$NAME" >/dev/null 2>&1 || true
  docker network rm "$NET" >/dev/null 2>&1 || true
}
trap cleanup EXIT

docker network create --internal --subnet "$SUBNET" "$NET" >/dev/null
# shellcheck disable=SC2086
docker run -d --name "$NAME" \
  --network "$NET" --ip "$IP" \
  --read-only --tmpfs /tmp:size=64m \
  --cap-drop ALL --security-opt no-new-privileges \
  --memory 512m --memory-swap 512m --cpus 1 --pids-limit 256 \
  -v "$ROOT/apps/runner:/app:ro" \
  "$IMAGE" $COMMAND >/dev/null

for _ in $(seq 1 60); do
  curl -sf "http://$IP:8080/" >/dev/null 2>&1 && break
  sleep 0.5
done
curl -sf "http://$IP:8080/" >/dev/null || {
  echo "e2e/runner.sh: the runner never came up on $IP:8080" >&2
  exit 1
}

python3 - "$IP" <<'EOF'
import json, socket, sys

ip = sys.argv[1]

def ws():
    s = socket.create_connection((ip, 8080), timeout=30)
    key = "dGhlIHNhbXBsZSBub25jZQ=="
    s.sendall(
        ("GET / HTTP/1.1\r\nHost: %s\r\nUpgrade: websocket\r\n"
         "Connection: Upgrade\r\nSec-WebSocket-Key: %s\r\n"
         "Sec-WebSocket-Version: 13\r\n\r\n" % (ip, key)).encode()
    )
    head = b""
    while b"\r\n\r\n" not in head:
        head += s.recv(1)
    assert b" 101 " in head.split(b"\r\n")[0], head
    return s

def send(s, text):
    data = text.encode()
    frame = bytes([0x81])
    n = len(data)
    if n < 126:
        frame += bytes([0x80 | n])
    elif n < 65536:
        frame += bytes([0x80 | 126]) + n.to_bytes(2, "big")
    else:
        frame += bytes([0x80 | 127]) + n.to_bytes(8, "big")
    s.sendall(frame + bytes([0xAB, 0xCD, 0xEF, 0x12]) + bytes(b ^ (0xAB, 0xCD, 0xEF, 0x12)[i % 4] for i, b in enumerate(data)))

def recv(s):
    hdr = s.recv(2)
    op, ln = hdr[0] & 0x0F, hdr[1] & 0x7F
    if ln == 126:
        ln = int.from_bytes(s.recv(2), "big")
    elif ln == 127:
        ln = int.from_bytes(s.recv(8), "big")
    body = b""
    while len(body) < ln:
        body += s.recv(ln - len(body))
    return op, body

def run(code, form, calls):
    s = ws()
    send(s, json.dumps({"code": code, "cpuMs": 200, "form": form}))
    replies = []
    done = None
    while done is None:
        op, body = recv(s)
        if op == 8:
            break
        m = json.loads(body)
        if "done" in m:
            done = m["done"]
        else:
            name, args = m["name"], m["args"]
            assert name in calls, "unexpected studio call %s" % name
            send(s, json.dumps({"id": m["id"], "value": calls[name](args)}))
            replies.append(name)
    s.close()
    return done, replies

projects = lambda args: [{"id": "p1", "name": "One", "updatedAt": 1}]

# good run, statements and arrow
done, _ = run("const ps = await studio.projects(); return ps.length;", "statements", {"projects": projects})
assert done.get("value") == 1 and done.get("logs") == [], done
done, _ = run("async () => { return (await studio.projects()).length; }", "expression", {"projects": projects})
assert done.get("value") == 1, done

# parallel calls
def two(args):
    return ["a.tsx"]
done, replies = run(
    "const [a, b] = await Promise.all([studio.projects(), studio.files('p1')]); return b;",
    "statements", {"projects": projects, "files": two},
)
assert done.get("value") == ["a.tsx"] and len(replies) == 2, (done, replies)

# refused fetch: no network in the runner
done, _ = run("return await fetch('https://example.com/');", "statements", {})
assert "error" in done, done

# endless loop dies at the CPU limit
done, _ = run("while(true){}", "statements", {})
assert "error" in done and "CPU" in done["error"], done

# memory bomb, then a good run again
done, _ = run("const a = []; while(true) a.push(new Uint8Array(1000000)); return 1;", "statements", {})
assert "error" in done, done
done, _ = run("41 + 1", "expression", {})
assert done.get("value") == 42, done

# wrong name lists the known calls
done, _ = run("return await studio.frobnicate();", "statements", {})
assert "error" in done and "known:" in done["error"] and "projects" in done["error"], done

# close mid-run: the run dies with the socket, no answer
s = ws()
send(s, json.dumps({"code": "await studio.projects(); return 1;", "cpuMs": 200, "form": "statements"}))
op, body = recv(s)
assert op == 1 and json.loads(body)["name"] == "projects"
s.close()

print("runner e2e: ok")
EOF
