import { expect, test, waitFor } from "./fixtures";

const infohash = process.env.HM_INFOHASH!;
const path = process.env.HM_PATH!;

test("plays through the service worker from the web seed, and a seek plays from the new position", async ({ page }) => {
  await page.goto(`/?t=${infohash}&path=${encodeURIComponent(path)}`);
  const video = page.locator("video");
  await expect(video).toHaveAttribute("src", /\/media\//);
  await page.evaluate(() => document.querySelector("video")!.play());
  await waitFor(page, () => {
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
  await waitFor(page, (t) => {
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

async function playAndSeek(page: import("@playwright/test").Page, fraction: number) {
  await page.evaluate(() => {
    const v = document.querySelector("video")!;
    v.muted = true;
    return v.play();
  });
  await waitFor(page, () => {
    const v = document.querySelector("video")!;
    return !v.paused && v.currentTime > 1;
  });
  const target = await page.evaluate((f) => {
    const v = document.querySelector("video")!;
    v.currentTime = Math.floor(v.duration * f);
    return v.currentTime;
  }, fraction);
  await waitFor(page, (t) => {
    const v = document.querySelector("video")!;
    return !v.seeking && !v.paused && v.currentTime > t + 1;
  }, target);
}

test("a range waiting in the owner tab moves to the next owner when that tab closes", async ({ profile }) => {
  const context = await profile();
  const first = context.pages()[0];
  // The owner's web seed requests never complete: whatever the second tab's player asks for waits on them.
  await first.route(`**/media/${infohash}/**`, () => undefined);
  await first.goto(`/?t=${infohash}&path=${encodeURIComponent(path)}`);
  await waitFor(first, () => (window as any).harborMedia.snapshot() != null);
  const second = await context.newPage();
  await second.goto(`/?t=${infohash}&path=${encodeURIComponent(path)}`);
  await second.evaluate(() => {
    const v = document.querySelector("video")!;
    v.muted = true;
    v.play().catch(() => undefined);
  });
  // The second tab does not own connections; its player's range is open in the first tab.
  expect(await second.evaluate(() => (window as any).harborMedia.snapshot())).toBeUndefined();
  await waitFor(first, () => (window as any).harborMedia.snapshot().served.ranges.length > 0);
  await first.close();
  // The second tab takes over connections and the player's request reaches it.
  await waitFor(second, () => (window as any).harborMedia.snapshot() != null);
  await waitFor(second, () => {
    const v = document.querySelector("video")!;
    return !v.paused && v.currentTime > 1;
  });
  await playAndSeek(second, 0.8);
});

test("plays and seeks with no OPFS, from bounded memory (a WebKit private session)", async ({ browser, browserName, baseURL }) => {
  // Google Chrome keeps OPFS in incognito; WebKit's ephemeral sessions have none, as Safari's private windows.
  test.skip(browserName !== "webkit", "this engine offers OPFS in ephemeral sessions");
  const context = await browser.newContext({ baseURL });
  const page = await context.newPage();
  await page.goto(`/?t=${infohash}&path=${encodeURIComponent(path)}`);
  await waitFor(page, () => (window as any).harborMedia.snapshot() != null);
  expect(await page.evaluate(() => (window as any).harborMedia.snapshot().storage)).toBe("memory");
  await playAndSeek(page, 0.7);
  await context.close();
});
