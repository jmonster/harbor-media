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
