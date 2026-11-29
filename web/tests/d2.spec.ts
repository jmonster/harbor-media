import { expect, state, test, waitFor } from "./fixtures";

const infohash = process.env.HM_INFOHASH!;
const path = process.env.HM_PATH!;
const nodeB = process.env.HM_NODE_B!;
const nodeBKey = process.env.HM_NODE_B_KEY!;
const webSeedPid = Number(process.env.HM_WEBSEED_PID);

test("killing the web seed doesn't stop playback: pieces keep coming over WebRTC Direct", async ({ page }) => {
  await page.goto(`/?t=${infohash}&path=${encodeURIComponent(path)}&nodes=${encodeURIComponent(nodeB)}`);
  // Both native nodes joined over WebRTC Direct: the web seed's own node, and node B.
  await waitFor(page, () => ((window as any).harborMedia.snapshot()?.peers ?? []).length >= 2);

  // Kill the server holding the web seed (and its node); the page is already loaded.
  process.kill(webSeedPid, "SIGKILL");
  // Once the browser notices the session is gone, nothing more can arrive from that node.
  await waitFor(page, () => ((window as any).harborMedia.snapshot()?.peers ?? []).length === 1);
  const before: (string | null)[] = await page.evaluate(() => (window as any).harborMedia.snapshot().sources);

  await page.evaluate(() => document.querySelector("video")!.play());
  await waitFor(page, () => {
    const v = document.querySelector("video")!;
    return !v.paused && v.currentTime > 1;
  });
  const target = await page.evaluate(() => {
    const v = document.querySelector("video")!;
    v.currentTime = Math.floor(v.duration * 0.7);
    return v.currentTime;
  });
  await waitFor(page, (t) => {
    const v = document.querySelector("video")!;
    return !v.seeking && !v.paused && v.currentTime > t + 2;
  }, target);

  const after: (string | null)[] = await page.evaluate(() => (window as any).harborMedia.snapshot().sources);
  const fresh = after.filter((s, i) => s != null && before[i] == null);
  expect(fresh.length).toBeGreaterThan(0);
  // Pieces node A had partly delivered when it died were finished by node B ("mixed"); every other new piece came from node B alone.
  const fromB = fresh.filter((s) => s === `node:${nodeBKey.slice(0, 8)}`).length;
  expect(fresh.every((s) => s === `node:${nodeBKey.slice(0, 8)}` || s === "mixed"), await state(page)).toBe(true);
  expect(fresh.length - fromB).toBeLessThanOrEqual(8);
  expect(fromB).toBeGreaterThan(0);
  expect(await page.evaluate(() => (window as any).harborMedia.snapshot().connections)).toBe(2);
});
