import { expect, test, waitFor } from "./fixtures";

const post = process.env.HM_POST!;
const server = process.env.HM_SERVER!;
const infohash = process.env.HM_INFOHASH!;

async function playAndSeek(page: import("@playwright/test").Page) {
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
}

test("playback resolves from the post alone", async ({ page }) => {
  await page.goto(`/?post=${post}&server=${encodeURIComponent(server)}`);
  await expect(page.locator("video")).toHaveAttribute("src", new RegExp(`/media/${infohash}/`));
  const resolved = await page.evaluate(() => (window as any).harborMedia.post());
  expect(resolved.infohash).toBe(infohash);
  expect(resolved.files[0].durationMs).toBeGreaterThan(0);
  await playAndSeek(page);
});

test("a post deleted on one server plays from the other server's node", async ({ page }) => {
  // Server A no longer has the post and its node unpinned it (checked by the caller); server B and its node remain.
  await page.goto(`/?post=${post}&server=${encodeURIComponent(server)}&origin=${encodeURIComponent(process.env.HM_ORIGIN!)}`);
  await expect(page.locator("video")).toHaveAttribute("src", new RegExp(`/media/${infohash}/`));
  await playAndSeek(page);
  const sources: (string | null)[] = await page.evaluate(() => (window as any).harborMedia.snapshot().sources);
  expect(sources.some((s) => s != null)).toBe(true);
});
