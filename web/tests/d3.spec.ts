import { expect, test, waitFor } from "./fixtures";

const infohash = process.env.HM_INFOHASH!;
const path = process.env.HM_PATH!;
const url = (extra = "") => `/?t=${infohash}&path=${encodeURIComponent(path)}${extra}`;
const kind = (s: string) => s.split(":")[0];

test("a second browser receives most of its pieces from the first, introduced through hm_signal", async ({ profile }) => {
  // The first viewer fetches the whole video.
  const first = (await profile()).pages()[0];
  await first.goto(url("&fetch=all"));
  await waitFor(first, () => {
    const s = (window as any).harborMedia.snapshot();
    return s && s.sources.every((x: string | null) => x != null);
  });

  // The second viewer plays it, seeking once.
  const second = (await profile()).pages()[0];
  await second.goto(url());
  await waitFor(second, () => ((window as any).harborMedia.snapshot()?.peers ?? []).some((p: { label: string }) => p.label.startsWith("browser:")));
  await second.evaluate(() => document.querySelector("video")!.play());
  await waitFor(second, () => {
    const v = document.querySelector("video")!;
    return !v.paused && v.currentTime > 2;
  });
  const target = await second.evaluate(() => {
    const v = document.querySelector("video")!;
    v.currentTime = Math.floor(v.duration * 0.6);
    return v.currentTime;
  });
  await waitFor(second, (t) => {
    const v = document.querySelector("video")!;
    return !v.seeking && !v.paused && v.currentTime > t + 2;
  }, target);

  const sources: string[] = (await second.evaluate(() => (window as any).harborMedia.snapshot().sources)).filter((s: string | null) => s != null);
  const counts = new Map<string, number>();
  for (const s of sources) counts.set(kind(s), (counts.get(kind(s)) ?? 0) + 1);
  console.log(`second browser's pieces: ${JSON.stringify(Object.fromEntries(counts))}`);
  expect(counts.get("browser") ?? 0).toBeGreaterThan(sources.length / 2);
  // The first browser uploaded them.
  const uploaded = await first.evaluate(() => (window as any).harborMedia.snapshot().peers.filter((p: { label: string }) => p.label.startsWith("browser:")).reduce((n: number, p: { uploaded: number }) => n + p.uploaded, 0));
  expect(uploaded).toBeGreaterThan(0);
});
