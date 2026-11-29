import { expect, state, test, waitFor } from "./fixtures";

const harbor = process.env.HM_HARBOR!;
const clip = process.env.HM_CLIP!;
const nodes = process.env.HM_NODES!.split(" ");

test("Harbor web: a post with a video says Published once the servers hold it, and another browser plays it", async ({ profile }) => {
  // Three Harbor tabs each load Metro's development bundle (several MB of unminified JS) before acting.
  test.setTimeout(180_000);
  // The author: create an identity, attach a video, post.
  const author = (await profile()).pages()[0];
  await author.goto(harbor);
  await author.getByText("Create new identity").click();
  await author.getByPlaceholder("Enter display name").fill(`Media ${Date.now().toString(36)}`);
  await author.getByText("Continue", { exact: true }).click();
  await author.locator('[aria-label="Profile"]').locator("visible=true").first().waitFor({ timeout: 60_000 });
  // Harbor loads harbor-media when it first needs it; load it here so this tab owns connections.
  await author.evaluate(async () => {
    const script = document.createElement("script");
    script.type = "module";
    script.src = "/hm/harbor-media.js";
    await new Promise((resolve, reject) => {
      script.onload = resolve;
      script.onerror = reject;
      document.head.appendChild(script);
    });
    await (globalThis as any).harborMedia.ready;
  });
  // The author posts from a second tab: the first owns connections, so the second hashes and seeds through it.
  const tab = await author.context().newPage();
  await tab.goto(harbor);
  await tab.locator('[aria-label="New post"]').locator("visible=true").first().click({ timeout: 60_000 });
  await tab.locator('[data-testid="composeSubmit"]').waitFor();
  await tab.getByPlaceholder("What's on your mind?").fill("A test clip");
  await tab.setInputFiles('[data-testid="composer-attach-video-input"]', clip);
  await tab.locator('[data-testid="composeSubmit"]').click();
  try {
    await tab.getByText("Published", { exact: true }).waitFor({ timeout: 60_000 });
  } catch (error) {
    const dump = async (p: import("@playwright/test").Page) => p.evaluate(() => JSON.stringify((globalThis as any).harborMedia?.state?.()));
    throw new Error(`${(error as Error).message}\nowner tab: ${await dump(author)}\nposting tab: ${await dump(tab)}`);
  }

  // Both servers' nodes hold every piece, and the first tab is the one seeding.
  const src = await tab.locator('[data-testid="post-media"]').locator("visible=true").first().getAttribute("src");
  const infohash = /\/media\/([0-9a-f]{64})\//.exec(src ?? "")?.[1];
  expect(infohash).toBeTruthy();
  expect(await tab.evaluate((ih) => (globalThis as any).harborMedia.snapshot(ih), infohash)).toBeUndefined();
  expect(await author.evaluate((ih) => (globalThis as any).harborMedia.snapshot(ih) != null, infohash)).toBe(true);
  for (const node of nodes) {
    const status = await (await fetch(`${node}/media/${infohash}.json`)).json();
    expect(status.have).toBe(status.pieces);
  }

  // A viewer with nothing cached finds the post and plays it.
  const viewer = (await profile()).pages()[0];
  await viewer.goto(harbor);
  const video = viewer.locator('[data-testid="post-media"]').locator("visible=true").first();
  await video.waitFor({ timeout: 60_000 });
  await expect(video).toHaveAttribute("src", new RegExp(`/media/${infohash}/`));
  await video.evaluate((v: HTMLVideoElement) => {
    v.muted = true;
    return v.play();
  });
  await waitFor(viewer, () => {
    const v = [...document.querySelectorAll<HTMLVideoElement>('[data-testid="post-media"]')].find((e) => e.offsetParent);
    return !!v && !v.paused && v.currentTime > 1;
  });
  const seekTarget = await video.evaluate((v: HTMLVideoElement) => {
    v.currentTime = Math.floor(v.duration * 0.6);
    return v.currentTime;
  });
  await waitFor(viewer, (t) => {
    const v = [...document.querySelectorAll<HTMLVideoElement>('[data-testid="post-media"]')].find((e) => e.offsetParent);
    return !!v && !v.seeking && !v.paused && v.currentTime > t + 1;
  }, seekTarget);
  expect(await viewer.evaluate((ih) => {
    const s = (globalThis as any).harborMedia.snapshot(ih);
    return s.sources.filter((x: string | null) => x != null).length;
  }, infohash), await state(viewer)).toBeGreaterThan(0);
});
