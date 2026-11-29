import { expect, state, test, waitFor } from "./fixtures";

const post = process.env.HM_POST!;
const server = process.env.HM_SERVER!;
const media = process.env.HM_MEDIA!;
const infohash = process.env.HM_INFOHASH!;
const polycentricPids = process.env.HM_POLYCENTRIC_PIDS!.split(" ").map(Number);

async function resolvedPost(page: import("@playwright/test").Page) {
  await waitFor(page, () => (window as any).harborMedia?.post?.() != null);
  return page.evaluate(() => (window as any).harborMedia.post());
}

async function play(page: import("@playwright/test").Page) {
  await page.evaluate(() => document.querySelector("video")!.play());
  await waitFor(page, () => {
    const v = document.querySelector("video")!;
    return !v.paused && v.currentTime > 1;
  });
  const target = await page.evaluate(() => {
    const v = document.querySelector("video")!;
    v.currentTime = Math.floor(v.duration * 0.6);
    return v.currentTime;
  });
  await waitFor(page, (t) => {
    const v = document.querySelector("video")!;
    return !v.seeking && !v.paused && v.currentTime > t + 1;
  }, target);
}

test("with both Polycentric servers stopped, a browser resolves the post's media through a cached native node and plays it", async ({ page }) => {
  // First visit, servers up: the browser learns the post and the nodes' contacts.
  await page.goto(`/?post=${post}&server=${encodeURIComponent(server)}&origin=${encodeURIComponent(media)}`);
  expect((await resolvedPost(page)).resolvedFrom).toBe("server");
  await play(page);
  await waitFor(page, () => (window as any).harborMedia.snapshot()?.authorList != null);

  // Every Polycentric server goes away, and so do the pieces this browser stored.
  for (const pid of polycentricPids) process.kill(pid, "SIGKILL");
  await page.goto("/index.html");
  await page.evaluate(async () => {
    const root = await navigator.storage.getDirectory();
    for await (const name of (root as any).keys()) await root.removeEntry(name, { recursive: true });
  });

  // Second visit: no server answers; the node HTTP origin is not used either.
  await page.goto(`/?post=${post}&server=${encodeURIComponent(server)}`);
  const resolved = await resolvedPost(page);
  expect(resolved.resolvedFrom).toBe("cache");
  expect(resolved.infohash).toBe(infohash);
  await play(page);
  // The author's BEP 44 list came from the DHT through a cached node, verified in this browser.
  await waitFor(page, () => (window as any).harborMedia.snapshot()?.authorList != null);
  const snapshot = await page.evaluate(() => (window as any).harborMedia.snapshot());
  expect(snapshot.authorList.infohashes).toContain(infohash);
  const fetched = snapshot.sources.filter((s: string | null) => s != null);
  expect(fetched.length).toBeGreaterThan(0);
  expect(fetched.every((s: string) => s.startsWith("node:")), await state(page)).toBe(true);
});
