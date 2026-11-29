// The milestone checks in the browsers themselves through WebDriver: the Safari
// app (safaridriver) and Firefox (geckodriver, headless). Playwright drives its
// own WebKit build, not Safari, and its Firefox build lags the installed one.
// Usage: node tests/webdriver.mjs <safari|firefox> <d1|d2|d4|d5|d7> with the
// same HM_* environment the Playwright specs read.
import { Builder } from "selenium-webdriver";
import firefox from "selenium-webdriver/firefox.js";
import safari from "selenium-webdriver/safari.js";

const env = process.env;
const base = env.HM_BASE;
const [browser, milestone] = process.argv.slice(2);
const label = { safari: "Safari", firefox: "Firefox" }[browser];

async function session() {
  if (browser === "firefox") {
    // A fresh profile per session (geckodriver's default), so OPFS and the service worker start empty.
    return new Builder().forBrowser("firefox").setFirefoxOptions(new firefox.Options().addArguments("-headless")).build();
  }
  return new Builder().forBrowser("safari").setSafariOptions(new safari.Options()).build();
}

/** Waits for `fn` (run in the page) to return true; on timeout, fails with the swarm state. */
async function waitFor(driver, fn, arg, timeout = 20_000) {
  const end = Date.now() + timeout;
  for (;;) {
    if (await driver.executeScript(`return (${fn})(arguments[0])`, arg).catch(() => false)) return;
    if (Date.now() > end) throw new Error(`timed out: ${fn}\nstate: ${await state(driver)}`);
    await new Promise((r) => setTimeout(r, 100));
  }
}

function state(driver) {
  return driver
    .executeScript(() => {
      const v = document.querySelector("video");
      const s = window.harborMedia?.snapshot?.();
      const counts = {};
      for (const x of s?.sources ?? []) if (x) counts[x] = (counts[x] ?? 0) + 1;
      return JSON.stringify({ video: v && { time: v.currentTime, paused: v.paused, readyState: v.readyState, error: v.error?.message }, peers: s?.peers?.map((p) => p.label), pieces: counts });
    })
    .catch((e) => String(e));
}

async function emptyStorage(driver, origin = base) {
  await driver.get(`${origin}/index.html`);
  await driver.executeAsyncScript(`const done = arguments[arguments.length - 1];
    navigator.storage.getDirectory().then(async (root) => { for await (const n of root.keys()) await root.removeEntry(n, { recursive: true }); })
      .then(() => indexedDB.deleteDatabase("harbor-media")).then(() => done(), (e) => done(String(e)));`);
}

const playing = (v) => `(() => { const v = ${v}; return !!v && !v.paused && v.currentTime > 1; })`;

/** Plays the first matching video, then seeks to `fraction` and waits for playback past it. */
async function playAndSeek(driver, selector = "video", fraction = 0.6) {
  const v = `[...document.querySelectorAll('${selector}')].find((e) => e.offsetParent || e.tagName === 'VIDEO' && e.isConnected)`;
  await waitFor(driver, `() => !!(${v})`, undefined, 60_000);
  await driver.executeScript(`const v = ${v}; v.muted = true; v.play();`);
  await waitFor(driver, playing(v));
  const target = await driver.executeScript(`const v = ${v}; v.currentTime = Math.floor(v.duration * ${fraction}); return v.currentTime;`);
  await waitFor(driver, `(t) => { const v = ${v}; return !v.seeking && !v.paused && v.currentTime > t + 1; }`, target);
}

const sources = (driver) => driver.executeScript(() => window.harborMedia.snapshot().sources);
const expect = (ok, message) => {
  if (!ok) throw new Error(message);
};

const scenarios = {
  async d1(driver) {
    await emptyStorage(driver);
    await driver.get(`${base}/?t=${env.HM_INFOHASH}&path=${encodeURIComponent(env.HM_PATH)}`);
    await playAndSeek(driver, "video", 0.7);
    const served = await driver.executeScript(() => window.harborMedia.snapshot().served);
    expect(served.ranges.some((r) => r.start > 0), "the seek was not a new range");
    const fetched = (await sources(driver)).filter((s) => s != null);
    expect(fetched.length > 0 && fetched.every((s) => s.startsWith("web:")), `pieces: ${fetched.slice(0, 5)}`);
  },
  async d2(driver) {
    await emptyStorage(driver);
    await driver.get(`${base}/?t=${env.HM_INFOHASH}&path=${encodeURIComponent(env.HM_PATH)}&nodes=${encodeURIComponent(env.HM_NODE_B)}`);
    await waitFor(driver, `() => (window.harborMedia.snapshot()?.peers ?? []).length >= 2`);
    process.kill(Number(env.HM_WEBSEED_PID), "SIGKILL");
    await waitFor(driver, `() => (window.harborMedia.snapshot()?.peers ?? []).length === 1`);
    const before = await sources(driver);
    await playAndSeek(driver, "video", 0.7);
    const fresh = (await sources(driver)).filter((s, i) => s != null && before[i] == null);
    expect(fresh.length > 0 && fresh.every((s) => s === `node:${env.HM_NODE_B_KEY.slice(0, 8)}`), `fresh pieces: ${[...new Set(fresh)]}`);
  },
  async d4(driver) {
    await emptyStorage(driver);
    await driver.get(`${base}/?post=${env.HM_POST}&server=${encodeURIComponent(env.HM_SERVER)}`);
    await waitFor(driver, `() => window.harborMedia?.post?.() != null`);
    expect((await driver.executeScript(() => window.harborMedia.post().infohash)) === env.HM_INFOHASH, "wrong infohash");
    await playAndSeek(driver, "video", 0.5);
  },
  async d5(driver) {
    await emptyStorage(driver);
    await driver.get(`${base}/?post=${env.HM_POST}&server=${encodeURIComponent(env.HM_SERVER)}&origin=${encodeURIComponent(env.HM_MEDIA)}`);
    await waitFor(driver, `() => window.harborMedia?.post?.()?.resolvedFrom === "server"`);
    await playAndSeek(driver);
    await waitFor(driver, `() => window.harborMedia.snapshot()?.authorList != null`);
    for (const pid of env.HM_POLYCENTRIC_PIDS.split(" ")) process.kill(Number(pid), "SIGKILL");
    await driver.get(`${base}/index.html`);
    await driver.executeAsyncScript(`const done = arguments[arguments.length - 1];
      navigator.storage.getDirectory().then(async (root) => { for await (const n of root.keys()) await root.removeEntry(n, { recursive: true }); }).then(() => done(), (e) => done(String(e)));`);
    await driver.get(`${base}/?post=${env.HM_POST}&server=${encodeURIComponent(env.HM_SERVER)}`);
    await waitFor(driver, `() => window.harborMedia?.post?.()?.resolvedFrom === "cache"`);
    await playAndSeek(driver);
    await waitFor(driver, `() => window.harborMedia.snapshot()?.authorList != null`);
    const snap = await driver.executeScript(() => window.harborMedia.snapshot());
    expect(snap.authorList.infohashes.includes(env.HM_INFOHASH), "the author's list lacks the post");
    const fetched = snap.sources.filter((s) => s != null);
    expect(fetched.length > 0 && fetched.every((s) => s.startsWith("node:")), `pieces: ${[...new Set(fetched)]}`);
  },
  async d7(driver) {
    await emptyStorage(driver, env.HM_HARBOR);
    await driver.get(env.HM_HARBOR);
    const click = (xpath) => waitFor(driver, `() => { const e = document.evaluate(${JSON.stringify(xpath)}, document, null, 9, null).singleNodeValue; if (e) e.click(); return !!e; }`, undefined, 60_000);
    await click("//*[text()='Create new identity']");
    await waitFor(driver, `() => !!document.querySelector('input[placeholder="Enter display name"]')`);
    const name = await driver.findElement({ css: 'input[placeholder="Enter display name"]' });
    await name.sendKeys(`${label} ${Date.now().toString(36)}`);
    await click("//*[text()='Continue']");
    await waitFor(driver, `() => [...document.querySelectorAll('[aria-label="New post"]')].some((e) => e.offsetParent)`, undefined, 60_000);
    await driver.executeScript(() => [...document.querySelectorAll('[aria-label="New post"]')].find((e) => e.offsetParent).click());
    await waitFor(driver, `() => !!document.querySelector('[data-testid="composeSubmit"]')`);
    await (await driver.findElement({ css: 'textarea[placeholder="What\'s on your mind?"], [placeholder="What\'s on your mind?"]' })).sendKeys(`A ${label} clip`);
    await (await driver.findElement({ css: '[data-testid="composer-attach-video-input"]' })).sendKeys(env.HM_CLIP);
    await driver.executeScript(() => document.querySelector('[data-testid="composeSubmit"]').click());
    await waitFor(driver, `() => [...document.querySelectorAll('*')].some((e) => e.childElementCount === 0 && e.textContent === 'Published')`, undefined, 60_000);
    await playAndSeek(driver, '[data-testid="post-media"]');
  },
};

const run = scenarios[milestone];
if (!run || !label) {
  console.error(`usage: webdriver.mjs <safari|firefox> <${Object.keys(scenarios).join("|")}>`);
  process.exit(2);
}
const driver = await session();
const started = Date.now();
try {
  await run(driver);
  console.log(`${label} ${milestone}: passed (${((Date.now() - started) / 1000).toFixed(1)} s)`);
} catch (error) {
  console.error(`${label} ${milestone}: failed: ${error.message}`);
  process.exitCode = 1;
} finally {
  await driver.quit();
}
