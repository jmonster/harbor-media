import { expect, test, waitFor } from "./fixtures";

const post = process.env.HM_POST!;
const server = process.env.HM_SERVER!;
const infohash = process.env.HM_INFOHASH!;

test("playback resolves from the post alone", async ({ page }) => {
  await page.goto(`/?post=${post}&server=${encodeURIComponent(server)}`);
  await expect(page.locator("video")).toHaveAttribute("src", new RegExp(`/media/${infohash}/`));
  const resolved = await page.evaluate(() => (window as any).harborMedia.post());
  expect(resolved.infohash).toBe(infohash);
  expect(resolved.files[0].durationMs).toBeGreaterThan(0);
  await page.evaluate(() => document.querySelector("video")!.play());
  await waitFor(page, () => {
    const v = document.querySelector("video")!;
    return !v.paused && v.currentTime > 1;
  });
  const target = await page.evaluate(() => {
    const v = document.querySelector("video")!;
    v.currentTime = Math.floor(v.duration * 0.5);
    return v.currentTime;
  });
  await waitFor(page, (t) => {
    const v = document.querySelector("video")!;
    return !v.seeking && !v.paused && v.currentTime > t + 1;
  }, target);
});
