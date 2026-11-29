/**
 * The owner window: the one tab (elected by a Web Lock) that runs the WASM
 * core, holds every connection, and answers the service worker's range
 * requests with verified bytes from OPFS.
 */
import init, { Swarm } from "./wasm/hm_wasm.js";
import { type Broadcast, CHANNEL, type PeerView, type RangeControl, type RangeOpen, type RangeReply, mimeFor } from "./protocol";
import type { StorageReply, StorageRequest } from "./storage";

type FileInfo = { path: string; length: number; firstPiece: number; pieces: number };
type Ctx = {
  infohash: string;
  swarm: Swarm;
  files: FileInfo[];
  pieceLength: number;
  urls: string[];
  waiters: Map<number, (() => void)[]>;
  http: Map<number, AbortController>;
  sources: (string | null)[];
  saveTimer?: ReturnType<typeof setTimeout>;
};

/** Bytes handed to the player per chunk. */
const CHUNK = 512 * 1024;
const now = () => Math.floor(performance.now());

function randomPeerId(): Uint8Array {
  const id = new Uint8Array(20);
  id.set(new TextEncoder().encode("-HM0001-"));
  const alphabet = "0123456789abcdefghijklmnopqrstuvwxyz";
  const random = crypto.getRandomValues(new Uint8Array(12));
  for (let i = 0; i < 12; i++) id[8 + i] = alphabet.charCodeAt(random[i] % alphabet.length);
  return id;
}

function encodePath(path: string) {
  return path.split("/").map(encodeURIComponent).join("/");
}

export class Owner {
  private storage: Worker;
  private nextStorage = 1;
  private storageReplies = new Map<number, (reply: StorageReply) => void>();
  private swarms = new Map<string, Promise<Ctx>>();
  private origins = new Map<string, string>();
  private channel = new BroadcastChannel(CHANNEL);
  private nextStream = 1;
  private peerId = randomPeerId();
  /** What this window served the player: each range's start, and the bytes delivered. */
  readonly served = { ranges: [] as { path: string; start: number }[], bytes: 0 };

  private constructor(storageUrl: string) {
    this.storage = new Worker(storageUrl);
    this.storage.onmessage = (event: MessageEvent<StorageReply>) => {
      const resolve = this.storageReplies.get(event.data.id);
      this.storageReplies.delete(event.data.id);
      resolve?.(event.data);
    };
    this.channel.onmessage = (event: MessageEvent<Broadcast>) => this.onBroadcast(event.data);
    setInterval(() => {
      for (const pending of this.swarms.values())
        pending.then((ctx) => {
          ctx.swarm.tick(now());
          this.pump(ctx);
        }, () => undefined);
    }, 1000);
  }

  static async create(urls: { storage: string; wasm?: string }): Promise<Owner> {
    await init(urls.wasm ? { module_or_path: urls.wasm } : undefined);
    return new Owner(urls.storage);
  }

  private ask(msg: StorageRequest & { id: number }, transfer: Transferable[] = []): Promise<StorageReply> {
    return new Promise((resolve) => {
      this.storageReplies.set(msg.id, resolve);
      this.storage.postMessage(msg, transfer);
    });
  }

  private async read(infohash: string, file: number, offset: number, length: number): Promise<ArrayBuffer> {
    const reply = await this.ask({ op: "read", id: this.nextStorage++, infohash, file, offset, length });
    if ("error" in reply) throw new Error(reply.error);
    return (reply as { data: ArrayBuffer }).data;
  }

  private onBroadcast(msg: Broadcast) {
    if (msg.type === "watch") {
      this.origins.set(msg.infohash, msg.origin);
      this.swarm(msg.infohash).then((ctx) => this.publishState(ctx), () => undefined);
    } else if (msg.type === "playhead") {
      this.swarms.get(msg.infohash)?.then((ctx) => {
        const file = ctx.files.findIndex((f) => f.path === msg.path);
        if (file < 0 || !(msg.duration > 0)) return;
        const length = ctx.files[file].length;
        ctx.swarm.setByterate(file, length / msg.duration);
        ctx.swarm.setPlayhead(now(), file, Math.floor((msg.time / msg.duration) * length));
        this.pump(ctx);
      });
    }
  }

  /** The swarm for `infohash`, from OPFS when stored, else from its origin's `.torrent`. */
  swarm(infohash: string): Promise<Ctx> {
    let pending = this.swarms.get(infohash);
    if (!pending) {
      pending = this.open(infohash);
      this.swarms.set(infohash, pending);
      pending.catch(() => this.swarms.delete(infohash));
    }
    return pending;
  }

  private async open(infohash: string): Promise<Ctx> {
    const stored = (await this.ask({ op: "load", id: this.nextStorage++, infohash })) as { bits: ArrayBuffer | null; torrent: ArrayBuffer | null };
    const origin = this.origins.get(infohash) ?? location.origin;
    let torrent = stored.torrent ? new Uint8Array(stored.torrent) : undefined;
    let urls: string[] = [];
    const fetched = await fetch(`${origin}/media/${infohash}.torrent`).catch(() => undefined);
    if (fetched?.ok) {
      const bytes = new Uint8Array(await fetched.arrayBuffer());
      const probe = new Swarm(bytes, false, undefined, true, 1, this.peerId);
      if (probe.infohash() !== infohash) throw new Error("The server's torrent has another infohash");
      urls = probe.urlList() as string[];
      probe.free();
      torrent ??= bytes;
    }
    if (!torrent) throw new Error("Torrent not found");
    const seed = crypto.getRandomValues(new Uint32Array(1))[0];
    const swarm = new Swarm(torrent, false, stored.bits ? new Uint8Array(stored.bits) : undefined, true, seed, this.peerId);
    if (swarm.infohash() !== infohash) throw new Error("Stored torrent has another infohash");
    const ctx: Ctx = {
      infohash,
      swarm,
      files: swarm.files() as FileInfo[],
      pieceLength: swarm.pieceLength(),
      urls,
      waiters: new Map(),
      http: new Map(),
      sources: Array.from({ length: swarm.pieceCount() }, (_, p) => (swarm.havePiece(p) ? "stored" : null)),
    };
    for (let i = 0; i < urls.length; i++) swarm.addWebSeed(now());
    this.pump(ctx);
    return ctx;
  }

  private pump(ctx: Ctx) {
    for (let ev = ctx.swarm.poll(); ev !== undefined; ev = ctx.swarm.poll()) this.onEvent(ctx, ev);
  }

  private onEvent(ctx: Ctx, ev: any) {
    switch (ev.type) {
      case "httpGet":
        this.webSeed(ctx, ev);
        break;
      case "httpCancel":
        ctx.http.get(ev.id)?.abort();
        break;
      case "piece": {
        const data = ev.data as Uint8Array;
        this.storage.postMessage(
          { op: "write", infohash: ctx.infohash, file: ev.file, offset: ev.offset, data: data.buffer as ArrayBuffer } satisfies StorageRequest,
          [data.buffer],
        );
        ctx.sources[ev.piece] = ev.source;
        for (const resolve of ctx.waiters.get(ev.piece) ?? []) resolve();
        ctx.waiters.delete(ev.piece);
        this.channel.postMessage({ type: "piece", infohash: ctx.infohash, piece: ev.piece, source: ev.source } satisfies Broadcast);
        this.scheduleSave(ctx);
        break;
      }
      case "hashFailed":
        console.warn(`piece ${ev.piece} from ${ev.source} failed verification`);
        break;
    }
  }

  private scheduleSave(ctx: Ctx) {
    if (ctx.saveTimer) return;
    ctx.saveTimer = setTimeout(() => {
      ctx.saveTimer = undefined;
      const bits = ctx.swarm.bitfield();
      const torrent = ctx.swarm.torrentBytes();
      this.storage.postMessage({ op: "saveHave", infohash: ctx.infohash, bits: bits.buffer as ArrayBuffer, torrent: torrent.buffer as ArrayBuffer } satisfies StorageRequest, [bits.buffer, torrent.buffer]);
    }, 1000);
  }

  private webSeed(ctx: Ctx, ev: { id: number; seed: number; file: number; start: number; end: number }) {
    const controller = new AbortController();
    ctx.http.set(ev.id, controller);
    const url = ctx.urls[ev.seed] + encodePath(ctx.files[ev.file].path);
    (async () => {
      const response = await fetch(url, { headers: { Range: `bytes=${ev.start}-${ev.end - 1}` }, signal: controller.signal, cache: "no-store" });
      const whole = response.status === 200 && ev.start === 0 && ev.end === ctx.files[ev.file].length;
      if (response.status !== 206 && !whole) throw new Error(`web seed answered ${response.status}`);
      if (response.status === 206 && !response.headers.get("content-range")?.startsWith(`bytes ${ev.start}-`)) throw new Error("web seed sent another range");
      const reader = response.body!.getReader();
      for (;;) {
        const { done, value } = await reader.read();
        if (done) break;
        ctx.swarm.webSeedData(now(), ev.id, value);
        this.pump(ctx);
      }
      ctx.swarm.webSeedDone(now(), ev.id, true);
    })()
      .catch(() => ctx.swarm.webSeedDone(now(), ev.id, false))
      .finally(() => {
        ctx.http.delete(ev.id);
        this.pump(ctx);
      });
  }

  private waitPiece(ctx: Ctx, piece: number): Promise<void> {
    if (ctx.swarm.havePiece(piece)) return Promise.resolve();
    return new Promise((resolve) => {
      const list = ctx.waiters.get(piece) ?? [];
      list.push(resolve);
      ctx.waiters.set(piece, list);
    });
  }

  /** Answers one range request from the service worker. */
  async range(open: RangeOpen, port: MessagePort) {
    const reply = (msg: RangeReply, transfer: Transferable[] = []) => port.postMessage(msg, transfer);
    let ctx: Ctx;
    try {
      ctx = await this.swarm(open.infohash);
    } catch (error) {
      reply({ type: "error", status: 404, message: String((error as Error).message ?? error) });
      return;
    }
    const file = ctx.files.findIndex((f) => f.path === open.path);
    if (file < 0) {
      reply({ type: "error", status: 404, message: "No such file in this torrent" });
      return;
    }
    const info = ctx.files[file];
    const end = Math.min(open.end ?? info.length, info.length);
    reply({ type: "head", length: info.length, mime: mimeFor(info.path) });
    this.served.ranges.push({ path: info.path, start: open.start });
    const id = this.nextStream++;
    let pos = open.start;
    let closed = false;
    const close = () => {
      if (closed) return;
      closed = true;
      ctx.swarm.closeStream(now(), id);
      this.pump(ctx);
      port.close();
    };
    if (pos < end) {
      ctx.swarm.openStream(now(), id, file, pos);
      this.pump(ctx);
    }
    let busy = Promise.resolve();
    port.onmessage = (event: MessageEvent<RangeControl>) => {
      if (event.data.type === "cancel") return close();
      busy = busy.then(async () => {
        if (closed) return;
        if (pos >= end) {
          reply({ type: "end" });
          return close();
        }
        await this.waitPiece(ctx, info.firstPiece + Math.floor(pos / ctx.pieceLength));
        if (closed) return;
        const n = Math.min(ctx.swarm.verifiedRun(file, pos), end - pos, CHUNK);
        const data = await this.read(ctx.infohash, file, pos, n);
        pos += n;
        this.served.bytes += n;
        ctx.swarm.advanceStream(now(), id, pos);
        this.pump(ctx);
        reply({ type: "chunk", data }, [data]);
      }).catch((error) => {
        reply({ type: "error", status: 500, message: String(error?.message ?? error) });
        close();
      });
    };
  }

  /** Each piece's source for `infohash` (null while missing), once its swarm is open. */
  async sources(infohash: string): Promise<(string | null)[]> {
    return (await this.swarm(infohash)).sources.slice();
  }

  publishState(ctx: Ctx) {
    const peers: PeerView[] = (ctx.swarm.peerStats() as any[]).map((p) => ({ id: p.id, label: `peer:${p.id}`, downloaded: p.downloaded, uploaded: p.uploaded, pieces: p.pieces }));
    this.channel.postMessage({ type: "state", infohash: ctx.infohash, pieceCount: ctx.swarm.pieceCount(), sources: ctx.sources, peers } satisfies Broadcast);
  }
}
