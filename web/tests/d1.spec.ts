import { expect, test } from "./fixtures";

const infohash = process.env.HM_INFOHASH!;
const path = process.env.HM_PATH!;

test("plays through the service worker from the web seed, and a seek plays from the new position", async ({ page }) => {
  await page.goto(`/?t=${infohash}&path=${encodeURIComponent(path)}`);
  const video = page.locator("video");
  await expect(video).toHaveAttribute("src", /\/media\//);
  await page.evaluate(() => document.querySelector("video")!.play());
  await page.waitForFunction(() => {
    const v = document.querySelector("video")!;
    return !v.paused && v.currentTime > 1;
  });
  const before = await page.evaluate(() => (window as any).harborMedia.snapshot().served);
  expect(before.ranges.length).toBeGreaterThan(0);
  expect(before.bytes).toBeGreaterThan(0);

  const target = await page.evaluate(() => {
    const v = document.querySelector("video")!;
    v.currentTime = Math.floor(v.duration * 0.7);
    return v.currentTime;
  });
  await page.waitForFunction((t) => {
    const v = document.querySelector("video")!;
    return !v.seeking && !v.paused && v.currentTime > t + 1;
  }, target);

  const after = await page.evaluate(() => (window as any).harborMedia.snapshot().served);
  // The seek was answered by a range starting past the first one: the player
  // fetched the new position, not the whole file.
  expect(after.ranges.some((r: { start: number }) => r.start > 0)).toBe(true);
  const sources: (string | null)[] = await page.evaluate(() => (window as any).harborMedia.snapshot().sources);
  const fetched = sources.filter((s) => s != null);
  expect(fetched.length).toBeGreaterThan(0);
  expect(fetched.every((s) => s!.startsWith("web:"))).toBe(true);
});
