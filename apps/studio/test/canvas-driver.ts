/** Point the real mouse at elements inside an artboard's frame. */

import type { Layer } from "areia/source";
import type { Locator, Page } from "playwright";
import { expect } from "vite-plus/test";

import "./studio-probe.ts";

export interface Target {
  readonly page: Page;
  /** The artboard's id and its source file. */
  readonly artboard: string;
  readonly file: string;
}

export const boardOf = ({ page, artboard }: Target): Locator =>
  page.locator(`[data-artboard="${artboard}"]`);

/** An element of the artboard, on screen, once the frame shows the current build. */
export const onCanvas = async (target: Target, layer: Layer | undefined) => {
  if (!layer) {
    throw new Error("no such element");
  }

  const frame = boardOf(target).locator("iframe[title]");

  const element = target.page
    .frameLocator(`[data-artboard="${target.artboard}"] iframe[title]`)
    .locator(`[data-areia-source="${target.file}:${String(layer.start)}"]`);

  await expect.poll(() => element.count(), { timeout: 60_000 }).toBe(1);
  // Playwright ignores the canvas's scale inside a frame, so it is applied here.
  const outer = await frame.boundingBox();

  const inner = await element.evaluate((node) => ({
    ...node.getBoundingClientRect().toJSON(),
    full: window.innerWidth,
  }));

  if (!outer) {
    throw new Error("the frame has no box");
  }

  const scale = outer.width / inner.full;

  return {
    height: inner.height * scale,
    width: inner.width * scale,
    x: outer.x + inner.x * scale,
    y: outer.y + inner.y * scale,
  };
};

/** Wait until the artboard outlines its selection. */
export const outlined = async (target: Target): Promise<void> => {
  await expect
    .poll(() => boardOf(target).locator("[data-selection]").count(), { timeout: 60_000 })
    .toBe(1);
};

export const click = async (target: Target, layer: Layer | undefined): Promise<void> => {
  const box = await onCanvas(target, layer);
  await target.page.mouse.click(box.x + box.width / 2, box.y + box.height / 2);
  await expect
    .poll(() => target.page.evaluate(() => window.__studio.selected().element?.source.start), {
      timeout: 30_000,
    })
    .toBe(layer?.start);
  await outlined(target);
};

/** Zoom with the wheel until the artboard is drawn at `scale`. */
export const zoomTo = async (target: Target, scale: number): Promise<void> => {
  const card = boardOf(target);

  await expect.poll(async () => (await card.boundingBox()) !== null).toBe(true);
  const box = await card.boundingBox();

  const current = await card.evaluate(
    (element) =>
      element.getBoundingClientRect().width / Number(element.style.width.replace("px", "")),
  );

  await target.page.mouse.move((box?.x ?? 0) + 20, (box?.y ?? 0) + 20);
  await target.page.keyboard.down("Control");
  // One wheel step of this size; the point under the pointer stays where it is.
  await target.page.mouse.wheel(0, -200 * Math.log(scale / current));
  await target.page.keyboard.up("Control");
};
