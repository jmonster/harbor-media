// Records the Harbor web demo as one video of three browsers side by side: an author who makes a new
// account and posts a video, and two viewers. Run by `scripts/hm record` against its Harbor web stack.
//
// Each pane carries a panel drawn by this recorder (not by Harbor) that reads the page's own
// harborMedia.snapshot(): the torrent, where every piece came from, and the bytes exchanged with each peer.
import { chromium } from "playwright";
import { spawnSync } from "node:child_process";
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { join } from "node:path";

const harbor = process.env.HM_HARBOR;
const clip = process.env.HM_CLIP;
const nodes = process.env.HM_NODES.split(" ");
const out = process.env.HM_OUT;
const scratch = process.env.HM_TMP;
const PANE = { width: 800, height: 1080 };
const PANEL = 380;
const BLANK = `${harbor}hm-recorder-empty-tab`;

/** Runs in every page of a pane: the panel under Harbor. */
function panel({ role, height }) {
  const COLORS = { browser: "#a970ff", node: "#2bb3a3", web: "#8a94a6", stored: "#5fbf5f", mixed: "#e0a23a", missing: "#232830" };
  const NAMES = { browser: "other browsers (WebRTC)", node: "servers' seeders (WebRTC)", web: "servers over HTTP", stored: "this device's file", mixed: "several sources" };
  const mb = (bytes) => (bytes / 1e6).toFixed(1);
  const start = () => {
    const box = document.createElement("div");
    box.style.cssText = `position:fixed;left:0;right:0;bottom:0;height:${height}px;z-index:2147483647;pointer-events:none;box-sizing:border-box;` +
      "background:#0f1318;color:#e8ecf1;font:13px/1.45 ui-monospace,Menlo,monospace;padding:10px 14px;border-top:3px solid #f26b21;overflow:hidden";
    box.innerHTML = `<div style="display:flex;justify-content:space-between;font:600 17px/1.3 system-ui,sans-serif"><span>${role}</span>` +
      '<span style="font:11px/1.9 system-ui,sans-serif;color:#8a94a6">recorder panel · live from harborMedia.snapshot()</span></div>' +
      '<div data-hm="caption" style="font:15px/1.35 system-ui,sans-serif;color:#ffd9c2;min-height:42px;margin:4px 0 6px"></div>' +
      '<div data-hm="torrent" style="color:#8a94a6"></div>' +
      '<canvas data-hm="pieces" width="612" height="26" style="width:612px;height:26px;margin:6px 0;border:1px solid #2c333d"></canvas>' +
      '<div data-hm="sources"></div><pre data-hm="peers" style="margin:6px 0 0;font:inherit;white-space:pre"></pre>';
    document.documentElement.appendChild(box);
    // Harbor lays itself out in the space above the panel, fixed-position parts (toasts, sheets) included.
    const fit = document.createElement("style");
    fit.textContent = `body{height:calc(100vh - ${height}px)!important;min-height:0!important;transform:translateZ(0);overflow:hidden}`;
    document.documentElement.appendChild(fit);
    // Focusing a field scrolls the shortened body; keep Harbor's top edge at the top of the pane.
    const top = () => { if (document.body && document.body.scrollTop) document.body.scrollTop = 0; };
    document.addEventListener("scroll", top, true);
    const part = (name) => box.querySelector(`[data-hm="${name}"]`);
    const canvas = part("pieces");
    const draw = () => {
      top();
      part("caption").textContent = localStorage.getItem("hm-record-caption") ?? "";
      const api = globalThis.harborMedia;
      const swarms = api?.state?.().swarms ?? [];
      const swarm = swarms[swarms.length - 1];
      const snapshot = swarm && api.snapshot(swarm.infohash);
      if (!snapshot) {
        part("torrent").textContent = "no torrent open in this browser";
        return;
      }
      const { sources, peers } = snapshot;
      part("torrent").textContent = `BitTorrent v2 infohash ${swarm.infohash.slice(0, 16)}… · ${sources.length} pieces`;
      const g = canvas.getContext("2d");
      const counts = {};
      for (let x = 0; x < canvas.width; x++) {
        const from = Math.floor((x * sources.length) / canvas.width);
        const to = Math.max(from + 1, Math.floor(((x + 1) * sources.length) / canvas.width));
        const column = {};
        for (let i = from; i < to; i++) {
          const kind = sources[i] ? sources[i].split(":")[0] : "missing";
          column[kind] = (column[kind] ?? 0) + 1;
        }
        // A column shows the commonest source among its fetched pieces.
        const fetched = Object.keys(column).filter((kind) => kind !== "missing").sort((a, b) => column[b] - column[a]);
        g.fillStyle = COLORS[fetched[0] ?? "missing"] ?? "#ffffff";
        g.fillRect(x, 0, 1, canvas.height);
      }
      for (const source of sources) {
        const kind = source ? source.split(":")[0] : "missing";
        counts[kind] = (counts[kind] ?? 0) + 1;
      }
      part("sources").innerHTML = Object.keys(NAMES).filter((kind) => counts[kind])
        .map((kind) => `<span style="color:${COLORS[kind]}">■</span> ${counts[kind]} from ${NAMES[kind]}`).join("<br>") || "no pieces yet";
      part("peers").textContent = peers.slice(0, 6).map((p) => {
        const kind = p.label.startsWith("browser:") ? "browser" : p.label.startsWith("node:") ? "seeder " : "peer   ";
        return `${kind} ${(p.label.split(":")[1] ?? "").slice(0, 8).padEnd(8)}  has ${String(p.pieces).padStart(5)}  ↓ ${mb(p.downloaded).padStart(7)} MB  ↑ ${mb(p.uploaded).padStart(7)} MB`;
      }).join("\n");
    };
    setInterval(draw, 250);
    draw();
  };
  if (document.documentElement) start();
  else document.addEventListener("DOMContentLoaded", start);
}

const t0 = Date.now();
const log = [];
const note = (message) => {
  const line = `${((Date.now() - t0) / 1000).toFixed(1)}s ${message}`;
  log.push(line);
  console.log(line);
};
const dirs = [];
const panes = [];
async function pane(role) {
  const dir = mkdtempSync(join(scratch, "profile-"));
  dirs.push(dir);
  const context = await chromium.launchPersistentContext(dir, {
    channel: "chrome",
    viewport: PANE,
    recordVideo: { dir: join(scratch, "recording-panes"), size: PANE },
  });
  await context.addInitScript(panel, { role, height: PANEL });
  // An empty page on Harbor's origin, for a pane that has not opened Harbor yet or has left it.
  await context.route(BLANK, (route) => route.fulfill({ contentType: "text/html", body: "<!doctype html><title>Empty tab</title><body style='margin:0;background:#1b2027'>" }));
  const page = context.pages()[0] ?? (await context.newPage());
  const entry = { role, context, page, opened: Date.now() };
  panes.push(entry);
  await page.goto(BLANK);
  return entry;
}
/** Sets a pane's caption; it survives navigation within Harbor's origin. */
const caption = async (p, text) => {
  note(`${p.role}: ${text}`);
  await p.page.evaluate((t) => localStorage.setItem("hm-record-caption", t), text).catch(() => {});
};
/** Time for a person watching the recording to read the screen. */
const hold = (p, ms) => p.page.waitForTimeout(ms);
const shown = '[data-testid="post-media"]';
const playing = (p, after) => p.page.waitForFunction(([sel, t]) => {
  const v = [...document.querySelectorAll(sel)].find((e) => e.offsetParent);
  return !!v && !v.seeking && !v.paused && v.currentTime > t + 1;
}, [shown, after], { timeout: 30_000 });
const report = (p) => p.page.evaluate(() => {
  const api = globalThis.harborMedia;
  const swarms = api?.state?.().swarms ?? [];
  const swarm = swarms[swarms.length - 1];
  const s = swarm && api.snapshot(swarm.infohash);
  if (!s) return null;
  const pieces = {};
  for (const x of s.sources) { const k = x ? x.split(":")[0] : "missing"; pieces[k] = (pieces[k] ?? 0) + 1; }
  return { infohash: swarm.infohash, pieces, peers: s.peers.map((x) => ({ peer: x.label, has: x.pieces, downloaded: x.downloaded, uploaded: x.uploaded })) };
});
async function watch(p, text) {
  await p.page.goto(harbor);
  await caption(p, text);
  const video = p.page.locator(shown).locator("visible=true").first();
  await video.waitFor({ timeout: 60_000 });
  await video.scrollIntoViewIfNeeded();
  await video.evaluate((v) => { v.muted = true; return v.play(); });
  await playing(p, 0);
  return video;
}

let status = 1;
try {
  mkdirSync(out, { recursive: true });
  rmSync(join(scratch, "recording-panes"), { recursive: true, force: true });
  const [author, first, second] = await Promise.all([pane("Author"), pane("Viewer 1"), pane("Viewer 2")]);
  for (const p of [first, second]) await caption(p, "Not opened yet.");

  await author.page.goto(harbor);
  await caption(author, "1. A new account: create an identity.");
  await hold(author, 1500);
  // Harbor's sign-up entry is "Create new identity" in its wide layout and "Sign up" in the bar of narrower ones.
  await author.page.getByText("Create new identity").or(author.page.getByText("Sign up", { exact: true })).locator("visible=true").first().click();
  await author.page.getByPlaceholder("Enter display name").pressSequentially("Demo author", { delay: 70 });
  await hold(author, 600);
  await author.page.getByText("Continue", { exact: true }).click();
  await author.page.locator('[aria-label="New post"]').locator("visible=true").first().waitFor({ timeout: 60_000 });
  await hold(author, 1200);

  await caption(author, "2. New post with a 1 GB, 45-minute video attached.");
  await author.page.locator('[aria-label="New post"]').locator("visible=true").first().click();
  await author.page.getByPlaceholder("What's on your mind?").pressSequentially("A 1 GB video, published peer to peer", { delay: 40 });
  await author.page.setInputFiles('[data-testid="composer-attach-video-input"]', clip);
  await hold(author, 1500);
  await author.page.locator('[data-testid="composeSubmit"]').click();
  await caption(author, "3. No upload request: this browser hashes the file into a BitTorrent v2 torrent and seeds it to two servers' seeders as a peer.");
  await author.page.getByText("Published", { exact: true }).waitFor({ timeout: 300_000 });
  await caption(author, "4. Published: both servers' seeders hold every piece. This tab keeps seeding.");
  const infohash = (await report(author)).infohash;
  for (const node of nodes) note(`${node}: ${JSON.stringify(await (await fetch(`${node}/media/${infohash}.json`)).json())}`);
  await hold(author, 3000);

  await watch(first, "5. A second browser opens Harbor and plays the post. Pieces are verified against the signed post before the player gets them.");
  await hold(first, 8000);
  const video = await watch(second, "6. A third browser plays it: pieces now also come from the other browsers over WebRTC.");
  await second.page.waitForFunction(() => {
    const api = globalThis.harborMedia;
    const swarm = api?.state?.().swarms?.at(-1);
    return swarm && api.snapshot(swarm.infohash).sources.filter((s) => s?.startsWith("browser:")).length > 30;
  }, null, { timeout: 30_000 });
  await hold(second, 6000);

  const target = await video.evaluate((v) => (v.currentTime = Math.floor(v.duration * 0.6)));
  await caption(second, `7. Seek to minute ${Math.round(target / 60)} of 45: it plays about a second later. In the background this browser also collects pieces, so viewers keep the file available.`);
  await playing(second, target);
  await hold(second, 6000);

  await caption(author, "8. The author leaves: this tab is closed.");
  await hold(author, 1500);
  await author.page.goto(BLANK);
  const firstVideo = first.page.locator(shown).locator("visible=true").first();
  const firstTarget = await firstVideo.evaluate((v) => (v.currentTime = Math.floor(v.duration * 0.3)));
  await caption(first, `9. With the author gone, seek to minute ${Math.round(firstTarget / 60)}: it plays from the seeders and the other viewer.`);
  await playing(first, firstTarget);
  await hold(first, 8000);

  const reports = { "Viewer 1": await report(first), "Viewer 2": await report(second) };
  note(`final: ${JSON.stringify(reports)}`);
  const videos = [];
  for (const p of [author, first, second]) {
    const recorded = p.page.video();
    await p.context.close();
    videos.push({ path: await recorded.path(), delay: (p.opened - Math.min(...panes.map((x) => x.opened))) / 1000 });
  }
  // Panes start within a moment of each other; each is padded by its own start so the three stay in step.
  const filter = videos.map((v, i) => `[${i}:v]tpad=start_duration=${v.delay.toFixed(3)}:start_mode=clone,fps=30,setsar=1[v${i}]`).join(";") +
    `;${videos.map((_, i) => `[v${i}]`).join("")}hstack=inputs=${videos.length}[v]`;
  const file = join(out, "harbor-media-demo.mp4");
  const encode = spawnSync("ffmpeg", ["-loglevel", "error", "-y", ...videos.flatMap((v) => ["-i", v.path]), "-filter_complex", filter,
    "-map", "[v]", "-c:v", "libx264", "-preset", "medium", "-crf", "23", "-pix_fmt", "yuv420p", "-movflags", "+faststart", file], { encoding: "utf8" });
  if (encode.status !== 0) throw new Error(`ffmpeg failed: ${encode.stderr}`);
  writeFileSync(join(out, "harbor-media-demo.log"), `${log.join("\n")}\n`);
  note(`wrote ${file}`);
  status = 0;
} catch (error) {
  note(`FAIL: ${error.stack ?? error.message}`);
  for (const p of panes) await p.page.screenshot({ path: join(out, `failed-${p.role.replace(" ", "-").toLowerCase()}.png`) }).catch(() => {});
  writeFileSync(join(out, "harbor-media-demo.log"), `${log.join("\n")}\n`);
} finally {
  for (const p of panes) await p.context.close().catch(() => {});
  for (const dir of dirs) rmSync(dir, { recursive: true, force: true });
  rmSync(join(scratch, "recording-panes"), { recursive: true, force: true });
  process.exit(status);
}
