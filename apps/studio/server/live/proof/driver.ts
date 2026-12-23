import { StudioClient } from "areia/live";
import type { ProofWindowLive } from "./live-window.ts";

/**
 * The person's side of the proof: a headless Chromium tab that edits every
 * 50 ms, answers screenshots, and records what it saw. It runs bundled
 * (see proof/run.ts), with the harness address in the page query.
 *
 * Two modes: `load` appends a marker line to proof-pricing.tsx at 20 Hz while the
 * harness counts bytes and messages in both directions at the WebSocket;
 * `keystroke` types one character per call just before the tail sentinel,
 * so the harness can interleave agent edits above and below exactly.
 */

const params = new URLSearchParams(location.search);
const wsUrl = params.get("url") ?? "";
const project = params.get("project") ?? "proof";
const mode = params.get("mode") ?? "load";

/** Bytes and messages in both directions, counted at the socket. */
const traffic = { received: 0, recvBytes: 0, sent: 0, sentBytes: 0 };

const RealWebSocket = window.WebSocket;

/** Bytes of a received message: binary frames measure, text counts. */
const receivedBytesOf = (data: string | ArrayBuffer | Blob): number => {
  if (data instanceof ArrayBuffer) {
    return data.byteLength;
  }

  if (data instanceof Blob) {
    return data.size;
  }

  return data.length;
};

/** Bytes of an outbound message without branching on its type. */
const byteLengthOf = (data: string | Blob | BufferSource): number => {
  if (data instanceof ArrayBuffer) {
    return data.byteLength;
  }

  if (data instanceof Blob) {
    return data.size;
  }

  if (ArrayBuffer.isView(data)) {
    return data.byteLength;
  }

  // SAFETY: the client only sends JSON strings; every binary shape is
  // measured above.
  return (data as string).length;
};

class CountingSocket extends RealWebSocket {
  override send(data: string | Blob | BufferSource): void {
    traffic.sent += 1;
    traffic.sentBytes += byteLengthOf(data);

    super.send(data);
  }

  override addEventListener(
    type: string,
    listener: EventListenerOrEventListenerObject | null,
    options?: boolean | AddEventListenerOptions,
  ): void {
    if (type === "message" && listener !== null) {
      const count = (event: Event): void => {
        // SAFETY: message events on this socket always carry data.
        const message = event as MessageEvent;
        // SAFETY: the server only sends JSON text; binary frames, if any,
        // arrive as ArrayBuffer or Blob.
        const data = message.data as string | ArrayBuffer | Blob;

        traffic.received += 1;
        traffic.recvBytes += receivedBytesOf(data);

        if ("handleEvent" in listener) {
          listener.handleEvent(event);
        } else {
          listener.call(this, event);
        }
      };

      super.addEventListener(type, count, options);

      return;
    }

    // A null listener is a no-op at runtime, here as on a real socket.
    if (listener !== null) {
      super.addEventListener(type, listener, options);
    }
  }
}

window.WebSocket = CountingSocket;

const arrivals: { at: number; bytes: number; version: number }[] = [];

// The session cookie rides the upgrade on its own: the page signed in
// before this bundle loaded, so there is nothing to pass.
const client = new StudioClient(wsUrl, project, {
  onRemote: () => {
    arrivals.push({
      at: Date.now(),
      bytes: 0,
      version: client.currentVersion,
    });
  },
});

const acked: string[] = [];
let sent = 0;

const stored = Number(localStorage.getItem("studio-proof-n") ?? "0");
let n = Number.isFinite(stored) ? stored : 0;

const live: ProofWindowLive = {
  acked,
  arrivals,
  pending: () => client.pendingCount,
  ready: false,
  received: () => traffic.received,
  recvBytes: () => traffic.recvBytes,
  sent: () => sent,
  sentBytes: () => traffic.sentBytes,
  version: () => client.currentVersion,
  view: () => [...client.view],
};

window.__live = live;

client.connect();

const headlineOf = (text: string): string =>
  /<h1>(?<headline>.*?)<\/h1>/u.exec(text)?.groups?.headline ?? "?";

client.provideShots(() => {
  const canvas = document.createElement("canvas");
  canvas.width = 600;
  canvas.height = 400;

  const ctx = canvas.getContext("2d");

  if (ctx === null) {
    return Promise.reject(new Error("no 2d context"));
  }

  ctx.fillStyle = "#14141a";
  ctx.fillRect(0, 0, canvas.width, canvas.height);
  ctx.fillStyle = "#f5f5f0";
  ctx.font = "32px sans-serif";
  ctx.fillText(headlineOf(client.view.get("proof-pricing.tsx") ?? ""), 20, 80);
  ctx.font = "16px sans-serif";
  ctx.fillText(`version ${client.currentVersion}`, 20, 130);

  return Promise.resolve({
    missing: [],
    png: canvas.toDataURL("image/png").split(",", 2)[1] ?? "",
  });
});

const settle = async (insert: string, file: string, at: number): Promise<void> => {
  await client.submitEdits([{ end: at, file, insert, start: at }]);
  acked.push(`${client.currentVersion}:${insert}`);
  sent += 1;
};

if (mode === "load") {
  const tick = (): void => {
    const text = client.view.get("proof-pricing.tsx");

    if (text === undefined || !live.ready) {
      return;
    }

    const insert = `\n// person ${n}`;
    n += 1;
    localStorage.setItem("studio-proof-n", String(n));

    void settle(insert, "proof-pricing.tsx", text.length);
  };

  const timer = window.setInterval(tick, 50);

  const readyTimer = window.setInterval(() => {
    if (client.currentVersion > 0 && client.view.has("proof-pricing.tsx")) {
      window.clearInterval(readyTimer);
      live.ready = true;
      client.setSelection({ artboard: "proof-pricing" });
    }
  }, 100);

  window.__stop = () => {
    window.clearInterval(timer);
    window.clearInterval(readyTimer);
  };
} else {
  // Keystroke mode: the harness drives one character per call, just before
  // the tail sentinel, so agent edits above and below interleave exactly.
  const key = {
    caret: (): number => {
      const text = client.view.get("keystroke.txt") ?? "";

      return text.indexOf("// tail sentinel");
    },
    stop: (): void => undefined,
    type: (ch: string): void => {
      const at = key.caret();

      if (at !== -1 && client.currentVersion > 0) {
        void settle(ch, "keystroke.txt", at);
      }
    },
    typed: (): string[] => [...acked],
  };

  window.__key = key;

  const readyTimer = window.setInterval(() => {
    if (client.currentVersion > 0 && client.view.has("keystroke.txt")) {
      window.clearInterval(readyTimer);
      live.ready = true;
    }
  }, 100);

  window.__stop = () => {
    window.clearInterval(readyTimer);
  };
}
