/// <reference lib="webworker" />
/**
 * Forwards `/media/<infohash>/<path>` range requests from media elements and
 * navigations to the one window that owns connections, and streams the
 * verified bytes it returns. Requests the window itself makes (`fetch`, with
 * an empty destination) go to the network untouched, so a page served by a
 * seeder reaches the web seed at the same path.
 */
import type { RangeControl, RangeOpen, RangeReply } from "./protocol";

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

/** How often a range in flight checks that its owner window still exists. */
const OWNER_CHECK_MS = 1000;
/** Owner windows a range may move through (each closing while it was open). */
const MAX_HANDOVERS = 3;

class OwnerGone extends Error {}

/** One range request's conversation with an owner window over a MessagePort. */
type Conversation = { next(): Promise<RangeReply>; post(message: RangeControl): void; end(): void };

/** Opens `[start, end)` of a file in the owner window. A closed window answers
 * nothing on its port, so the conversation watches that the window exists. */
async function converse(infohash: string, path: string, start: number, end: number | null): Promise<Conversation> {
  const client = await findOwner();
  const channel = new MessageChannel();
  const port = channel.port1;
  const replies: RangeReply[] = [];
  let wake: (() => void) | undefined;
  let gone = false;
  const watch = setInterval(async () => {
    if (await worker.clients.get(client.id)) return;
    gone = true;
    if (owner === client.id) owner = undefined;
    wake?.();
  }, OWNER_CHECK_MS);
  port.onmessage = (event) => {
    replies.push(event.data);
    wake?.();
  };
  const open: RangeOpen = { type: "open", infohash, path, start, end };
  client.postMessage({ type: "range", request: open }, [channel.port2]);
  return {
    async next() {
      while (!replies.length) {
        if (gone) throw new OwnerGone("The owner window closed");
        await new Promise<void>((resolve) => (wake = resolve));
      }
      wake = undefined;
      return replies.shift()!;
    },
    post: (message) => port.postMessage(message),
    end: () => clearInterval(watch),
  };
}

/** A conversation and its first reply, moving to the next owner while the one asked closes. */
async function opened(infohash: string, path: string, start: number, end: number | null): Promise<[Conversation, RangeReply]> {
  for (let attempt = 0; ; attempt++) {
    const conversation = await converse(infohash, path, start, end);
    try {
      return [conversation, await conversation.next()];
    } catch (error) {
      conversation.end();
      if (!(error instanceof OwnerGone) || attempt >= MAX_HANDOVERS) throw error;
    }
  }
}

async function serve(request: Request, infohash: string, path: string): Promise<Response> {
  const range = parseRange(request.headers.get("range"));
  if (!range) return new Response("Unsupported range", { status: 416 });
  const file = decodeURIComponent(path);
  let [conversation, head] = await opened(infohash, file, range.start, range.end);
  if (head.type === "error") {
    conversation.end();
    return new Response(head.message, { status: head.status });
  }
  if (head.type !== "head") {
    conversation.end();
    return new Response("Bad owner reply", { status: 502 });
  }
  const length = head.length;
  const end = Math.min(range.end ?? length, length);
  if (range.start >= length || range.start >= end) {
    conversation.end();
    conversation.post({ type: "cancel" });
    return new Response(null, { status: 416, headers: { "Content-Range": `bytes */${length}` } });
  }
  const headers = new Headers({
    "Content-Type": head.mime,
    "Content-Length": String(end - range.start),
    "Accept-Ranges": "bytes",
    "Cache-Control": "no-store",
    "X-Harbor-Media": "verified",
  });
  const partial = request.headers.has("range");
  if (partial) headers.set("Content-Range", `bytes ${range.start}-${end - 1}/${length}`);
  if (request.method === "HEAD") {
    conversation.end();
    conversation.post({ type: "cancel" });
    return new Response(null, { status: partial ? 206 : 200, headers });
  }
  let delivered = 0;
  let handovers = 0;
  const body = new ReadableStream<Uint8Array>({
    async pull(controller) {
      try {
        for (;;) {
          try {
            conversation.post({ type: "pull" });
            const reply = await conversation.next();
            if (reply.type === "chunk") {
              delivered += reply.data.byteLength;
              controller.enqueue(new Uint8Array(reply.data));
            } else if (reply.type === "end") {
              conversation.end();
              controller.close();
            } else throw new Error(reply.type === "error" ? reply.message : "Bad owner reply");
            return;
          } catch (error) {
            // The owner closed mid-response: the next owner continues from the byte reached, within this response.
            conversation.end();
            if (!(error instanceof OwnerGone) || ++handovers > MAX_HANDOVERS) throw error;
            const [next, again] = await opened(infohash, file, range.start + delivered, range.end);
            conversation = next;
            if (again.type !== "head" || again.length !== length) throw new Error("The next owner answered differently");
          }
        }
      } catch (error) {
        controller.error(error);
      }
    },
    cancel() {
      conversation.end();
      conversation.post({ type: "cancel" });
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
