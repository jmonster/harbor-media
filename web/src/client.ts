/**
 * Page-side entry: registers the service worker, takes part in the owner
 * election (a Web Lock held for the window's lifetime), and serves the
 * worker's probes and range requests when this window owns connections.
 */
import { type Broadcast, CHANNEL, OWNER_LOCK, type Watch } from "./protocol";
import { Owner, type Published } from "./owner";

export type Started = {
  owner: () => Owner | undefined;
  /** Tells the owner (now, and whichever window owns later) to open a swarm. */
  watch: (watch: Omit<Watch, "type">) => void;
  /** Hashes files into a torrent and seeds it: in this window if it owns connections, else through the owner. */
  publish: (files: File[], name: string, onProgress?: (done: number, total: number) => void) => Promise<Published>;
  /** Seeds a published torrent to each server's node; `onPublished(origin)` once that node holds every piece. */
  seedTo: (infohash: string, origins: string[], onPublished: (origin: string) => void) => Promise<void>;
  /** Requests waiting on the owner window, with the last reply each got (diagnostics). */
  requests: () => { type: string; id: string; last?: string }[];
};

type Request = Extract<Broadcast, { type: "publish" } | { type: "seed" }>;
type Pending = { message: Request; onReply: (reply: Broadcast) => void; last?: string };

export async function startHarborMedia(urls: { worker: string; storage: string; wasm?: string; hasher?: string }): Promise<Started> {
  let owner: Owner | undefined;
  const sw = navigator.serviceWorker;
  sw.addEventListener("message", (event) => {
    const port = event.ports[0];
    if (event.data?.type === "probe") port?.postMessage({ owner: !!owner });
    else if (event.data?.type === "range") {
      if (owner) owner.range(event.data.request, port);
      else port.postMessage({ type: "error", status: 503, message: "This window does not own connections" });
    }
  });
  sw.startMessages();
  await sw.register(urls.worker, { scope: "/" });
  await sw.ready;
  if (!sw.controller) await new Promise<void>((resolve) => sw.addEventListener("controllerchange", () => resolve(), { once: true }));
  const elected = new Promise<void>((resolve, reject) => {
    navigator.locks
      .request(OWNER_LOCK, async () => {
        owner = await Owner.create(urls);
        sw.controller?.postMessage({ type: "owner" });
        resolve();
        await new Promise(() => undefined);
      })
      .catch(reject);
    // Another window may already own connections; the page works either way.
    navigator.locks.query().then((state) => {
      if (state.held?.some((l) => l.name === OWNER_LOCK) && !owner) resolve();
    });
  });
  await elected;
  const channel = new BroadcastChannel(CHANNEL);
  const watched: Watch[] = [];
  // Requests to the owner window, resent to whichever window owns next until they finish.
  const pending = new Map<string, Pending>();
  // Torrents this window published through the owner: a new owner seeds them from these files.
  const mine = new Map<string, { torrent: Uint8Array; files: File[] }>();
  channel.onmessage = (event: MessageEvent<Broadcast>) => {
    const msg = event.data;
    if (msg.type === "owner-ready") {
      for (const w of watched) channel.postMessage(w);
      for (const p of pending.values()) channel.postMessage(p.message);
    } else if ("id" in msg) {
      const p = pending.get(msg.id);
      if (p) p.last = msg.type;
      p?.onReply(msg);
    }
  };
  const ask = (message: Request, onReply: (reply: Broadcast, finish: () => void) => void) => {
    const finish = () => pending.delete(message.id);
    pending.set(message.id, { message, onReply: (reply) => onReply(reply, finish) });
    channel.postMessage(message);
  };
  return {
    owner: () => owner,
    requests: () => [...pending.values()].map((p) => ({ type: p.message.type, id: p.message.id, last: p.last })),
    watch: (w) => {
      const msg: Watch = { type: "watch", ...w };
      watched.push(msg);
      channel.postMessage(msg);
    },
    publish: (files, name, onProgress) => {
      if (owner) return owner.publish(files, name, onProgress);
      return new Promise((resolve, reject) => {
        ask({ type: "publish", id: crypto.randomUUID(), files, name }, (reply, finish) => {
          if (reply.type === "progress") onProgress?.(reply.done, reply.total);
          else if (reply.type === "published") {
            finish();
            mine.set(reply.published.infohash, { torrent: reply.published.torrent, files });
            resolve(reply.published);
          } else if (reply.type === "failed") {
            finish();
            reject(new Error(reply.message));
          }
        });
      });
    },
    seedTo: async (infohash, origins, onPublished) => {
      if (owner) return owner.seedTo(infohash, origins, onPublished);
      const left = new Set(origins);
      const message: Request = { type: "seed", id: crypto.randomUUID(), infohash, origins, ...mine.get(infohash) };
      ask(message, (reply, finish) => {
        if (reply.type === "seeded" && left.delete(reply.origin)) {
          // A new owner is asked only for the origins still waiting.
          message.origins = [...left];
          onPublished(reply.origin);
          if (!left.size) finish();
        } else if (reply.type === "failed") finish();
      });
    },
  };
}
