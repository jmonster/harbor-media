/** The demo page: one video played through the service worker, with a map of where each piece came from. */
import { startHarborMedia } from "./client";
import { type Broadcast, CHANNEL } from "./protocol";

const params = new URLSearchParams(location.search);
const infohash = params.get("t") ?? "";
const path = params.get("path") ?? "";
const origin = params.get("origin") ?? location.origin;
const nodes = (params.get("nodes") ?? "").split(",").filter(Boolean);

const video = document.querySelector("video")!;
const canvas = document.querySelector("canvas")!;
const status = document.querySelector("#status")!;
const legend = document.querySelector("#legend")!;
const channel = new BroadcastChannel(CHANNEL);

let sources: (string | null)[] = [];
const COLORS: Record<string, string> = { web: "#3b82f6", node: "#22c55e", browser: "#a855f7", stored: "#a3a3a3", mixed: "#eab308" };
const kind = (s: string) => s.split(":")[0];
const color = (s: string | null) => (s ? COLORS[kind(s)] ?? "#f97316" : "#e5e5e5");

function draw() {
  const n = sources.length;
  if (!n) return;
  const cols = Math.ceil(Math.sqrt(n * 4));
  const size = Math.max(2, Math.floor(canvas.width / cols));
  const ctx = canvas.getContext("2d")!;
  canvas.height = Math.ceil(n / cols) * size;
  ctx.clearRect(0, 0, canvas.width, canvas.height);
  sources.forEach((s, i) => {
    ctx.fillStyle = color(s);
    ctx.fillRect((i % cols) * size, Math.floor(i / cols) * size, size - 1, size - 1);
  });
  const counts = new Map<string, number>();
  for (const s of sources) if (s) counts.set(s, (counts.get(s) ?? 0) + 1);
  legend.textContent = [...counts].map(([s, c]) => `${s}: ${c}`).join("  ·  ");
}

channel.onmessage = (event: MessageEvent<Broadcast>) => {
  const msg = event.data;
  if (msg.type === "owner-ready" || msg.infohash !== infohash) return;
  if (msg.type === "state") sources = msg.sources;
  else if (msg.type === "piece") sources[msg.piece] = msg.source;
  draw();
};

const playhead = () => channel.postMessage({ type: "playhead", infohash, path, time: video.currentTime, duration: video.duration } satisfies Broadcast);
for (const e of ["loadedmetadata", "seeking", "timeupdate"]) video.addEventListener(e, playhead);

let started: Awaited<ReturnType<typeof startHarborMedia>> | undefined;
(window as any).harborMedia = {
  /** Synchronous, for checks: peers, piece sources, served ranges and connections created. */
  snapshot: () => started?.owner()?.snapshot(infohash),
};

if (!infohash || !path) {
  status.textContent = "Open with ?t=<infohash>&path=<file path>";
} else {
  status.textContent = "Starting…";
  started = await startHarborMedia({ worker: "/sw.js", storage: "/storage.js" });
  started.watch({ infohash, origin, nodes, fetchAll: params.get("fetch") === "all" });
  video.src = `/media/${infohash}/${path.split("/").map(encodeURIComponent).join("/")}`;
  status.textContent = `${path} · ${infohash.slice(0, 16)}…`;
}
