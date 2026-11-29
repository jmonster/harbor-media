/// <reference lib="webworker" />
/**
 * Forwards `/media/<infohash>/<path>` range requests from media elements and
 * navigations to the one window that owns connections, and streams the
 * verified bytes it returns. Requests the window itself makes (`fetch`, with
 * an empty destination) go to the network untouched, so a page served by a
 * seeder reaches the web seed at the same path.
 */
import type { RangeOpen, RangeReply } from "./protocol";

const worker = self as unknown as ServiceWorkerGlobalScope;
const MEDIA = /^\/media\/([0-9a-f]{64})\/(.+)$/;

worker.addEventListener("install", (event) => event.waitUntil(worker.skipWaiting()));
worker.addEventListener("activate", (event) => event.waitUntil(worker.clients.claim()));

let owner: string | undefined;
const waiting: ((id: string) => void)[] = [];

worker.addEventListener("message", (event) => {
  const source = event.source as Client | null;
  if (event.data?.type === "owner" && source) {
    owner = source.id;
    for (const resolve of waiting.splice(0)) resolve(source.id);
  }
});

function ask(client: Client, message: unknown, timeoutMs: number): Promise<any> {
  return new Promise((resolve, reject) => {
    const channel = new MessageChannel();
    const timer = setTimeout(() => reject(new Error("no reply")), timeoutMs);
    channel.port1.onmessage = (event) => {
      clearTimeout(timer);
      resolve(event.data);
    };
    client.postMessage(message, [channel.port2]);
  });
}

/** The owner window: the recorded one if alive, else whichever window says it owns, else the next to announce. */
async function findOwner(): Promise<Client> {
  if (owner) {
    const client = await worker.clients.get(owner);
    if (client) return client;
    owner = undefined;
  }
  const windows = await worker.clients.matchAll({ type: "window" });
  const replies = await Promise.allSettled(windows.map(async (client) => ((await ask(client, { type: "probe" }, 1000)).owner ? client : undefined)));
  const found = replies.flatMap((r) => (r.status === "fulfilled" && r.value ? [r.value] : []))[0];
  if (found) {
    owner = found.id;
    return found;
  }
  // The owner may have announced itself while the probes were out.
  if (owner) {
    const client = await worker.clients.get(owner);
    if (client) return client;
  }
  const id = await new Promise<string>((resolve, reject) => {
    waiting.push(resolve);
    setTimeout(() => reject(new Error("No window owns connections")), 15000);
  });
  const client = await worker.clients.get(id);
  if (!client) throw new Error("The owner window closed");
  return client;
}

function parseRange(header: string | null): { start: number; end: number | null } | undefined {
  if (!header) return { start: 0, end: null };
  const m = /^bytes=(\d*)-(\d*)$/.exec(header.trim());
  if (!m) return undefined;
  if (m[1] === "") return undefined; // Suffix ranges: media elements do not send them.
  return { start: Number(m[1]), end: m[2] === "" ? null : Number(m[2]) + 1 };
}

async function serve(request: Request, infohash: string, path: string): Promise<Response> {
  const range = parseRange(request.headers.get("range"));
  if (!range) return new Response("Unsupported range", { status: 416 });
  const client = await findOwner();
  const channel = new MessageChannel();
  const port = channel.port1;
  const replies: RangeReply[] = [];
  let wake: (() => void) | undefined;
  port.onmessage = (event) => {
    replies.push(event.data);
    wake?.();
  };
  const next = async (): Promise<RangeReply> => {
    while (!replies.length) await new Promise<void>((resolve) => (wake = resolve));
    wake = undefined;
    return replies.shift()!;
  };
  const open: RangeOpen = { type: "open", infohash, path: decodeURIComponent(path), start: range.start, end: range.end };
  client.postMessage({ type: "range", request: open }, [channel.port2]);
  const head = await next();
  if (head.type === "error") return new Response(head.message, { status: head.status });
  if (head.type !== "head") return new Response("Bad owner reply", { status: 502 });
  const end = Math.min(range.end ?? head.length, head.length);
  if (range.start >= head.length || range.start >= end) {
    port.postMessage({ type: "cancel" });
    return new Response(null, { status: 416, headers: { "Content-Range": `bytes */${head.length}` } });
  }
  const headers = new Headers({
    "Content-Type": head.mime,
    "Content-Length": String(end - range.start),
    "Accept-Ranges": "bytes",
    "Cache-Control": "no-store",
    "X-Harbor-Media": "verified",
  });
  const partial = request.headers.has("range");
  if (partial) headers.set("Content-Range", `bytes ${range.start}-${end - 1}/${head.length}`);
  if (request.method === "HEAD") {
    port.postMessage({ type: "cancel" });
    return new Response(null, { status: partial ? 206 : 200, headers });
  }
  const body = new ReadableStream<Uint8Array>({
    async pull(controller) {
      port.postMessage({ type: "pull" });
      const reply = await next();
      if (reply.type === "chunk") controller.enqueue(new Uint8Array(reply.data));
      else if (reply.type === "end") controller.close();
      else controller.error(new Error(reply.type === "error" ? reply.message : "Bad owner reply"));
    },
    cancel() {
      port.postMessage({ type: "cancel" });
    },
  }, { highWaterMark: 0 });
  return new Response(body, { status: partial ? 206 : 200, headers });
}

worker.addEventListener("fetch", (event) => {
  const url = new URL(event.request.url);
  if (url.origin !== worker.location.origin) return;
  const m = MEDIA.exec(url.pathname);
  if (!m || !["video", "audio", "document", "track"].includes(event.request.destination)) return;
  event.respondWith(serve(event.request, m[1], m[2]).catch((error) => new Response(String(error?.message ?? error), { status: 503 })));
});
