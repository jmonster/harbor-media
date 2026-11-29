import { defineConfig, devices } from "@playwright/test";
import { tmpdir } from "node:os";
import { join } from "node:path";

export default defineConfig({
  testDir: "tests",
  timeout: 60_000,
  fullyParallel: false,
  workers: 1,
  reporter: [["list"]],
  outputDir: join(process.env.HM_TMP ?? join(tmpdir(), "harbor-media"), "playwright"),
  use: { baseURL: process.env.HM_BASE, trace: "retain-on-failure" },
  projects: [
    // Google Chrome: Playwright's Chromium lacks H.264 and AAC.
    { name: "chromium", use: { ...devices["Desktop Chrome"], channel: "chrome" } },
    { name: "webkit", use: { ...devices["Desktop Safari"] } },
  ],
});
