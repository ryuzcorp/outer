import { expect, test } from "vite-plus/test";

import { parseEditorMessage, parseFrameMessage } from "../src/stage/protocol.ts";

const editorLoad = {
  assets: {},
  css: "body{}",
  entry: "pages/landing.tsx",
  height: 900,
  kind: "load",
  modules: { "pages/landing.tsx": "exports.default = () => null;" },
  requestId: 1,
  time: 0,
  token: "secret",
  width: 1440,
} as const;

test("the frame accepts a well-formed load and answers it", () => {
  const message = parseEditorMessage({ ...editorLoad });

  expect(message?.kind).toBe("load");

  if (message?.kind === "load") {
    expect(message.width).toBe(1440);
    expect(message.modules["pages/landing.tsx"]).toContain("exports.default");
  }
});

test("the editor ignores forged and malformed frame messages", () => {
  // Shape is valid whatever the token says; the host matches the token
  // against its iframe's window, and the browser test proves forged
  // messages change nothing.
  expect(parseFrameMessage({ kind: "pong", requestId: 1, token: "nope" })).not.toBeNull();

  // Unknown kinds, missing fields, wrong types.
  expect(parseFrameMessage({ kind: "party", token: "secret" })).toBeNull();
  expect(parseFrameMessage({ kind: "hit", requestId: 1, token: "secret" })).toBeNull();
  expect(
    parseFrameMessage({
      kind: "hit",
      copy: -1,
      mark: "a:1",
      requestId: 1,
      token: "secret",
    }),
  ).toBeNull();
  expect(
    parseFrameMessage({
      kind: "shot",
      height: 10,
      requestId: 1,
      token: "secret",
      width: 10,
    }),
  ).toBeNull();

  // Oversized snapshots are refused before they allocate.
  expect(
    parseFrameMessage({
      height: 10,
      kind: "shot",
      png: new ArrayBuffer(41_000_000),
      requestId: 1,
      token: "secret",
      width: 10,
    }),
  ).toBeNull();
});

test("the editor rejects pictures without ImageBitmap and accepts a hit", () => {
  // Node has no ImageBitmap, so every picture is rejected here; the
  // browser suites prove a well-formed shot is accepted in a real frame.
  const shot = parseFrameMessage({
    bitmap: new ArrayBuffer(16),
    height: 900,
    kind: "shot",
    requestId: 3,
    token: "secret",
    width: 1440,
  });

  expect(shot).toBeNull();

  const hit = parseFrameMessage({
    box: { height: 10, width: 20, x: 1, y: 2 },
    copy: 0,
    kind: "hit",
    mark: "pages/landing.tsx:12",
    requestId: 4,
    token: "secret",
  });

  expect(hit?.kind).toBe("hit");

  if (hit?.kind === "hit") {
    expect(hit.mark).toBe("pages/landing.tsx:12");
  }
});

test("the frame ignores editor messages with bad shapes or sizes", () => {
  expect(parseEditorMessage({ ...editorLoad, token: undefined })).toBeNull();
  expect(parseEditorMessage({ ...editorLoad, modules: {} })).toBeNull();
  expect(parseEditorMessage({ ...editorLoad, width: 0 })).toBeNull();
  expect(parseEditorMessage({ ...editorLoad, scale: undefined, kind: "snapshot" })).toBeNull();
  expect(parseEditorMessage({ kind: "seek", ms: -5, token: "secret" })).toBeNull();
  expect(
    parseEditorMessage({ end: 0, from: 0, kind: "play", loop: true, token: "secret" }),
  ).toBeNull();
  expect(
    parseEditorMessage({ end: 1000, from: -1, kind: "play", loop: true, token: "secret" }),
  ).toBeNull();
  expect(
    parseEditorMessage({ end: 1000, from: 0, kind: "play", loop: "yes", token: "secret" }),
  ).toBeNull();

  // A module over the per-file cap is refused.
  expect(
    parseEditorMessage({
      ...editorLoad,
      modules: { "big.tsx": "x".repeat(2_000_001) },
    }),
  ).toBeNull();

  // Assets are bounded in count and total: a shared project cannot flood
  // a viewer frame by frame.
  const assets: Record<string, string> = {};

  for (let index = 0; index < 201; index += 1) {
    assets[`img-${String(index)}.png`] = "data:image/png;base64,x";
  }

  expect(parseEditorMessage({ ...editorLoad, assets })).toBeNull();

  const huge: Record<string, string> = {};

  for (let index = 0; index < 22; index += 1) {
    huge[`img-${String(index)}.png`] = `data:image/png;base64,${"x".repeat(1_900_000)}`;
  }

  expect(parseEditorMessage({ ...editorLoad, assets: huge })).toBeNull();

  const fine = {
    "logo.png": "data:image/png;base64,x",
  };

  expect(parseEditorMessage({ ...editorLoad, assets: fine })?.kind).toBe("load");
});

test("the frame accepts seeks and freezes", () => {
  expect(parseEditorMessage({ kind: "freeze", token: "secret" })?.kind).toBe("freeze");

  // Text is edited in editor DOM now: the frame knows no text messages.
  expect(
    parseEditorMessage({
      copy: 0,
      kind: "begin-text",
      mark: "pages/landing.tsx:12",
      requestId: 9,
      token: "secret",
    }),
  ).toBeNull();
  expect(
    parseFrameMessage({
      kind: "typed",
      requestId: 9,
      text: "New headline",
      token: "secret",
    }),
  ).toBeNull();
});

test("an export frame is asked for by exact time, scale and paper", () => {
  const request = {
    full: false,
    kind: "render",
    ms: null,
    requestId: 2,
    scale: 3,
    token: "secret",
    transparent: true,
  } as const;

  expect(parseEditorMessage({ ...request })).toEqual(request);
  expect(parseEditorMessage({ ...request, ms: 1234.5 })?.kind).toBe("render");
  expect(parseEditorMessage({ ...request, ms: -1 })).toBeNull();
  expect(parseEditorMessage({ ...request, ms: Number.NaN })).toBeNull();
  expect(parseEditorMessage({ ...request, scale: 5 })).toBeNull();
  expect(parseEditorMessage({ ...request, full: undefined })).toBeNull();
});

const answer = (tracks: readonly object[]) =>
  parseFrameMessage({ kind: "tracks", ok: true, requestId: 3, token: "secret", tracks });

test("a frame's sounds are bounded in count and range", () => {
  const track = {
    duration: undefined,
    fadeIn: 0,
    fadeOut: 0,
    offset: 0,
    src: "sounds/wave.m4a",
    start: 500,
    volume: 0.5,
  };

  expect(answer([track])?.kind).toBe("tracks");
  expect(answer([{ ...track, volume: -1 }])).toBeNull();
  expect(answer([{ ...track, start: Number.POSITIVE_INFINITY }])).toBeNull();
  expect(answer(Array.from({ length: 65 }, () => track))).toBeNull();
  // An imported sound of a few megabytes passes; together they stay under
  // the bound of everything imported.
  expect(answer([{ ...track, src: "x".repeat(6_000_000) }])?.kind).toBe("tracks");
  expect(answer([{ ...track, src: "x".repeat(40_000_001) }])).toBeNull();
  // Without a real picture, a drawn frame is refused; a failure is heard.
  expect(
    parseFrameMessage({
      bitmap: {},
      height: 10,
      kind: "rendered",
      ok: true,
      requestId: 3,
      token: "secret",
      width: 10,
    }),
  ).toBeNull();
  expect(
    parseFrameMessage({
      error: "no paint",
      kind: "rendered",
      ok: false,
      requestId: 3,
      token: "secret",
    }),
  ).toMatchObject({ error: "no paint", ok: false });
});
