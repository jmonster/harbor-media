import { type BrowserContext, test as base } from "@playwright/test";
import { mkdirSync, mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

const root = process.env.HM_TMP ?? join(tmpdir(), "harbor-media");
mkdirSync(root, { recursive: true });

/**
 * Each page runs in its own persistent profile, as a person's browser does:
 * WebKit offers OPFS only outside ephemeral (private) sessions. `profile()`
 * opens further independent browsers for multi-peer tests. WebKit keeps
 * OPFS outside the profile directory, so each profile starts by emptying it.
 */
export const test = base.extend<{ profile: () => Promise<BrowserContext> }>({
  profile: async ({ playwright, browserName, baseURL }, use, info) => {
    const contexts: { context: BrowserContext; dir: string }[] = [];
    await use(async () => {
      const dir = mkdtempSync(join(root, "profile-"));
      const type = playwright[browserName];
      const context = await type.launchPersistentContext(dir, {
        ...(info.project.use as object),
        baseURL,
      });
      contexts.push({ context, dir });
      const page = context.pages()[0] ?? (await context.newPage());
      await page.goto("/index.html");
      await page.evaluate(async () => {
        const root = await navigator.storage.getDirectory();
        for await (const name of (root as any).keys()) await root.removeEntry(name, { recursive: true });
      });
      return context;
    });
    for (const { context, dir } of contexts) {
      await context.close();
      rmSync(dir, { recursive: true, force: true });
    }
  },
  page: async ({ profile }, use) => {
    const context = await profile();
    await use(context.pages()[0] ?? (await context.newPage()));
  },
});
export { expect } from "@playwright/test";

/** Swarm and player state for failure reports. */
export async function state(page: import("@playwright/test").Page) {
  return page.evaluate(() => {
    const v = document.querySelector("video");
    const s = (window as any).harborMedia?.snapshot();
    const counts: Record<string, number> = {};
    for (const x of s?.sources ?? []) if (x) counts[x] = (counts[x] ?? 0) + 1;
    return JSON.stringify({
      video: v && { time: v.currentTime, paused: v.paused, seeking: v.seeking, readyState: v.readyState, error: v.error?.message },
      peers: s?.peers.map((p: { label: string; downloaded: number }) => `${p.label} ${p.downloaded}`),
      pieces: counts,
      served: s && { ranges: s.served.ranges.map((r: { start: number }) => r.start), bytes: s.served.bytes },
    });
  });
}

/** `page.waitForFunction` that attaches the swarm state when it times out. */
export async function waitFor<A>(page: import("@playwright/test").Page, fn: (arg: A) => unknown, arg?: A, timeout = 20_000) {
  try {
    await page.waitForFunction(fn as any, arg, { timeout });
  } catch (error) {
    throw new Error(`${(error as Error).message}\nstate: ${await state(page)}`);
  }
}
