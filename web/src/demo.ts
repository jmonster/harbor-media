/** The demo page: one video played through the service worker, with a map of where each piece came from. */
import { startHarborMedia } from "./client";
import init, { getPostRequest, parsePost } from "./wasm/hm_wasm.js";
import { cacheGet, cacheSet } from "./cache";
import { type Broadcast, CHANNEL } from "./protocol";

const params = new URLSearchParams(location.search);
let infohash = params.get("t") ?? "";
let path = params.get("path") ?? "";
/** `?post=<identity>/<sequence>&server=<Polycentric server>`: everything else comes from the post. */
const postRef = params.get("post");
const server = params.get("server") ?? location.origin;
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
  if ((msg.type !== "state" && msg.type !== "piece") || msg.infohash !== infohash) return;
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

type PostFile = { path: string; role: string; mimeType: string; durationMs: number };
type MediaPost = { identity: string; authorKey: string; sequence: number; text: string; infohash: string; info: Uint8Array; files: PostFile[] };
let post: MediaPost | undefined;
/** Where the post came from: its server, or this browser's cache when no server answers. */
let resolvedFrom: "server" | "cache" | undefined;
if (postRef) {
  await init();
  const [identity, sequence] = postRef.split("/");
  try {
    const response = await fetch(`${server}/polycentric.v2.FeedsService/GetPost`, {
      method: "POST",
      headers: { "content-type": "application/grpc-web+proto", "x-grpc-web": "1" },
      body: getPostRequest(identity, Number(sequence)) as Uint8Array<ArrayBuffer>,
    });
    post = parsePost(new Uint8Array(await response.arrayBuffer())) as MediaPost;
    resolvedFrom = "server";
  } catch {
    post = await cacheGet<MediaPost>(`post:${postRef}`);
    if (post) resolvedFrom = "cache";
  }
}
if (post && resolvedFrom === "server") {
  // Kept so the post still resolves when no server answers.
  await cacheSet(`post:${postRef}`, post).catch((error) => console.error("caching the post", error));
}
if (postRef && !post) status.textContent = "This post is unreachable: no server answers and this browser has not seen it.";
if (post) {
  const file = post.files.find((f) => f.role === "stream") ?? post.files.find((f) => f.role === "original")!;
  infohash = post.infohash;
  path = file.path;
}
(window as any).harborMedia.post = () => post && { identity: post.identity, sequence: post.sequence, infohash: post.infohash, files: post.files, authorKey: post.authorKey, resolvedFrom };

if (!infohash || !path) {
  status.textContent = "Open with ?t=<infohash>&path=<file path>, or ?post=<identity>/<sequence>&server=<server>";
} else {
  status.textContent = "Starting…";
  started = await startHarborMedia({ worker: "/sw.js", storage: "/storage.js" });
  const file = post?.files.find((f) => f.path === path);
  started.watch({
    infohash,
    origin,
    nodes,
    fetchAll: params.get("fetch") === "all",
    info: post?.info,
    authorKey: post?.authorKey,
    duration: file?.durationMs ? { path, ms: file.durationMs } : undefined,
  });
  video.src = `/media/${infohash}/${path.split("/").map(encodeURIComponent).join("/")}`;
  status.textContent = post ? `${post.text || path} · post ${post.identity.slice(0, 8)}…/${post.sequence} · ${infohash.slice(0, 16)}…` : `${path} · ${infohash.slice(0, 16)}…`;
}
