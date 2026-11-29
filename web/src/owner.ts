/**
 * The owner window: the one tab (elected by a Web Lock) that runs the WASM
 * core, holds every connection, and answers the service worker's range
 * requests with verified bytes from OPFS.
 */
import init, { Swarm, choosePieceLength, makeTorrent, verifyAuthorList } from "./wasm/hm_wasm.js";
import type { HashReply, HashRequest } from "./hasher";
import { cacheGet, cacheSet } from "./cache";
import { type Broadcast, CHANNEL, type PeerView, type RangeControl, type RangeOpen, type RangeReply, mimeFor } from "./protocol";
import type { StorageReply, StorageRequest } from "./storage";
import { type Contact, DirectSession } from "./rtc-direct";
import { type BValue, bdecode, bencode, hex, text } from "./bencode";

/** A WebRTC session with another browser, shared by every torrent the two hold. */
type BrowserLink = { pc: RTCPeerConnection; peer: string; ended: Promise<void>; end: () => void };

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
  /** Live peers: the channel each wire session runs on, and who it is. */
  channels: Map<number, RTCDataChannel>;
  labels: Map<number, string>;
  /** Node keys this swarm has a channel to or is opening one to. */
  nodes: Set<string>;
  /** Browser peer ids (hex) this swarm has a channel to or is opening one to. */
  browserPeers: Set<string>;
  /** The author's BEP 44 list, as a node returned it and this browser verified it. */
  authorList?: { seq: number; infohashes: string[] };
  authorListError?: string;
  /** A torrent this browser published: its files are read straight from the picked File objects. */
  sourceFiles?: File[];
  /** Node keys by the server origin they were learned from, and the origins whose node holds every piece. */
  nodeOrigins: Map<string, string>;
  published: Set<string>;
  onPublished?: (origin: string) => void;
};

export type Published = { infohash: string; info: Uint8Array; torrent: Uint8Array; files: string[] };

/** At most this many peers per swarm. */
const MAX_PEERS = 30;
/** At most this many RTCPeerConnections open at once per page (Chrome refuses more than 500). */
const MAX_CONNECTIONS = 400;
const SEND_CHUNK = 64 * 1024;
const BUFFER_HIGH = 1 << 20;
const BUFFER_LOW = 256 << 10;

/** Bytes handed to the player per chunk. */
const CHUNK = 512 * 1024;
/** Piece bytes held in memory when the browser offers no OPFS (private sessions). */
const MEMORY_CAP = 256 << 20;

/**
 * Verified pieces in memory, least recently used first out. Used when OPFS
 * is unavailable; an evicted piece is forgotten by its swarm and fetched
 * again if wanted.
 */
class MemoryPieces {
  private pieces = new Map<string, Uint8Array>();
  private bytes = 0;
  constructor(private cap: number) {}

  /** Stores a piece; returns the pieces evicted to stay within the cap. */
  put(infohash: string, piece: number, data: Uint8Array): [string, number][] {
    const key = `${infohash}:${piece}`;
    const old = this.pieces.get(key);
    if (old) this.bytes -= old.byteLength;
    this.pieces.delete(key);
    this.pieces.set(key, data);
    this.bytes += data.byteLength;
    const evicted: [string, number][] = [];
    for (const [k, v] of this.pieces) {
      if (this.bytes <= this.cap || k === key) break;
      this.pieces.delete(k);
      this.bytes -= v.byteLength;
      const at = k.lastIndexOf(":");
      evicted.push([k.slice(0, at), Number(k.slice(at + 1))]);
    }
    return evicted;
  }

  get(infohash: string, piece: number): Uint8Array | undefined {
    const key = `${infohash}:${piece}`;
    const data = this.pieces.get(key);
    if (data) {
      this.pieces.delete(key);
      this.pieces.set(key, data);
    }
    return data;
  }
}
const now = () => Math.floor(performance.now());

function randomPeerId(): Uint8Array {
  const id = new Uint8Array(20);
  id.set(new TextEncoder().encode("-HM0001-"));
  const alphabet = "0123456789abcdefghijklmnopqrstuvwxyz";
  const random = crypto.getRandomValues(new Uint8Array(12));
  for (let i = 0; i < 12; i++) id[8 + i] = alphabet.charCodeAt(random[i] % alphabet.length);
  return id;
}

/** Resolves once ICE gathering finished (offers and answers carry their candidates). */
function gathered(pc: RTCPeerConnection): Promise<void> {
  if (pc.iceGatheringState === "complete") return Promise.resolve();
  return new Promise((resolve) => {
    const timer = setTimeout(done, 5000);
    function done() {
      clearTimeout(timer);
      pc.removeEventListener("icegatheringstatechange", changed);
      resolve();
    }
    function changed() {
      if (pc.iceGatheringState === "complete") done();
    }
    pc.addEventListener("icegatheringstatechange", changed);
  });
}

function encodePath(path: string) {
  return path.split("/").map(encodeURIComponent).join("/");
}

export class Owner {
  private storage: Worker;
  private nextStorage = 1;
  private storageReplies = new Map<number, (reply: StorageReply) => void>();
  private swarms = new Map<string, Promise<Ctx>>();
  private open_ = new Map<string, Ctx>();
  private origins = new Map<string, string>();
  private nodeOrigins = new Map<string, string[]>();
  private infos = new Map<string, Uint8Array>();
  private durations = new Map<string, { path: string; ms: number }>();
  private authors = new Map<string, string>();
  /** Native nodes this browser reached, kept across visits: they work with every server gone. */
  private contacts = new Map<string, Contact>();
  private contactsLoaded: Promise<void>;
  private sessions = new Map<string, Promise<DirectSession>>();
  /** RTCPeerConnections this page created. */
  connectionsCreated = 0;
  /** RTCPeerConnections this page holds open now; the budget applies to these. */
  private connectionsOpen = 0;
  /** Sessions with other browsers, by their peer id (hex). */
  private browsers = new Map<string, BrowserLink>();
  /** Offers sent and not yet answered: the session, and the node token of the browser offered to. */
  private offers = new Map<number, { link: BrowserLink; token: number }>();
  private nextOffer = 1;
  /** Nodes this page reached: they answer STUN, so browsers need no third-party STUN server. */
  private stunNodes = new Map<string, Contact>();
  private channel = new BroadcastChannel(CHANNEL);
  private nextStream = 1;
  private peerId = randomPeerId();
  /** What this window served the player: each range's start, and the bytes delivered. */
  readonly served = { ranges: [] as { path: string; start: number }[], bytes: 0 };
  /** Set when the browser offers no OPFS: pieces live in memory, bounded. */
  private memory?: MemoryPieces;

  private constructor(storageUrl: string) {
    this.storage = new Worker(storageUrl);
    this.storage.onmessage = (event: MessageEvent<StorageReply>) => {
      const resolve = this.storageReplies.get(event.data.id);
      this.storageReplies.delete(event.data.id);
      resolve?.(event.data);
    };
    this.channel.onmessage = (event: MessageEvent<Broadcast>) => this.onBroadcast(event.data);
    this.contactsLoaded = cacheGet<Contact[]>("contacts").then(
      (list) => {
        for (const c of list ?? []) this.contacts.set(c.key, c);
      },
      () => undefined,
    );
    this.channel.postMessage({ type: "owner-ready" } satisfies Broadcast);
    setInterval(() => {
      for (const pending of this.swarms.values())
        pending.then((ctx) => {
          ctx.swarm.tick(now());
          this.pump(ctx);
        }, () => undefined);
    }, 1000);
  }

  private urls: { storage: string; wasm?: string; hasher?: string } = { storage: "" };

  static async create(urls: { storage: string; wasm?: string; hasher?: string }): Promise<Owner> {
    await init(urls.wasm ? { module_or_path: urls.wasm } : undefined);
    const owner = new Owner(urls.storage);
    owner.urls = urls;
    const probe = await owner.ask({ op: "probe", id: owner.nextStorage++ });
    if ("error" in probe) {
      console.warn("OPFS is unavailable; pieces are kept in memory", probe.error);
      owner.memory = new MemoryPieces(MEMORY_CAP);
    }
    return owner;
  }

  /**
   * Hashes `files` into a torrent (in a worker) and starts seeding it from
   * the File objects themselves. The returned info dictionary goes in the post.
   */
  async publish(files: File[], name: string, onProgress?: (done: number, total: number) => void): Promise<Published> {
    if (!this.urls.hasher || !this.urls.wasm) throw new Error("Publishing needs the hasher and WASM URLs");
    const total = files.reduce((n, f) => n + f.size, 0);
    const pieceLength = choosePieceLength(total);
    const worker = new Worker(this.urls.hasher, { type: "module" });
    const entries = await new Promise<Extract<HashReply, { type: "done" }>["entries"]>((resolve, reject) => {
      worker.onmessage = (event: MessageEvent<HashReply>) => {
        const msg = event.data;
        if (msg.type === "progress") onProgress?.(msg.done, msg.total);
        else if (msg.type === "done") resolve(msg.entries);
        else reject(new Error(msg.message));
      };
      worker.postMessage({ wasm: new URL(this.urls.wasm!, location.href).href, pieceLength, files } satisfies HashRequest);
    }).finally(() => worker.terminate());
    const made = makeTorrent(name, pieceLength, entries) as Published;
    this.adopt(made.torrent, files);
    return made;
  }

  /**
   * Seeds a torrent this browser published from its picked files: after
   * hashing, or in a new owner window when the one seeding it closed.
   */
  adopt(torrent: Uint8Array, files: File[]): string {
    const seed = crypto.getRandomValues(new Uint32Array(1))[0];
    // An empty bitfield means every piece.
    const swarm = new Swarm(torrent, false, new Uint8Array(0), true, seed, this.peerId);
    const infohash = swarm.infohash();
    const leaf = (path: string) => path.slice(path.lastIndexOf("/") + 1);
    const existing = this.open_.get(infohash);
    if (existing || this.swarms.has(infohash)) {
      swarm.free();
      // Already open to watch (the same video is in a post on screen): it seeds from these files now.
      if (existing && !existing.sourceFiles) {
        existing.sourceFiles = existing.files.map((f) => files.find((file) => file.name === leaf(f.path))!);
        existing.swarm.haveEverything(now());
        existing.sources = existing.sources.map((s) => s ?? "stored");
        this.pump(existing);
      }
      return infohash;
    }
    const ctx: Ctx = {
      infohash,
      swarm,
      files: swarm.files() as FileInfo[],
      pieceLength: swarm.pieceLength(),
      urls: [],
      waiters: new Map(),
      http: new Map(),
      sources: Array.from({ length: swarm.pieceCount() }, () => "stored"),
      channels: new Map(),
      labels: new Map(),
      nodes: new Set(),
      browserPeers: new Set(),
      nodeOrigins: new Map(),
      published: new Set(),
      sourceFiles: (swarm.files() as FileInfo[]).map((f) => files.find((file) => file.name === leaf(f.path))!),
    };
    this.swarms.set(infohash, Promise.resolve(ctx));
    this.open_.set(infohash, ctx);
    return infohash;
  }

  /**
   * Seeds a published torrent to each server's node until that node holds
   * every piece; `onPublished` reports each origin once its node is complete.
   */
  async seedTo(infohash: string, origins: string[], onPublished: (origin: string) => void) {
    const ctx = await this.swarm(infohash);
    ctx.onPublished = onPublished;
    for (const origin of origins) {
      (async () => {
        // The node pins after reading the post from its server's feed.
        for (let wait = 100; ; wait = Math.min(wait * 2, 1000)) {
          const status = await fetch(`${origin}/media/${infohash}.json`, { cache: "no-store" }).catch(() => undefined);
          if (status?.ok) break;
          await new Promise((r) => setTimeout(r, wait));
        }
        const contact = (await (await fetch(`${origin}/media/node.json`)).json()) as Contact;
        ctx.nodeOrigins.set(contact.key, origin);
        await this.joinNode(ctx, contact);
        // The node may have held every piece before this call (it was already connected, as a seed).
        this.reportSeeded(ctx);
      })().catch((error) => console.warn("seeding to", origin, error));
    }
  }

  /** Reports each server whose node is connected and holds every piece, once. */
  private reportSeeded(ctx: Ctx) {
    const total = ctx.swarm.pieceCount();
    for (const p of ctx.swarm.peerStats() as { id: number; pieces: number }[]) {
      if (p.pieces !== total) continue;
      const label = ctx.labels.get(p.id) ?? "";
      const key = [...ctx.nodeOrigins.keys()].find((k) => label === `node:${k.slice(0, 8)}`);
      const origin = key && ctx.nodeOrigins.get(key);
      if (origin && !ctx.published.has(origin)) {
        ctx.published.add(origin);
        ctx.onPublished?.(origin);
      }
    }
  }

  private ask(msg: StorageRequest & { id: number }, transfer: Transferable[] = []): Promise<StorageReply> {
    return new Promise((resolve) => {
      this.storageReplies.set(msg.id, resolve);
      this.storage.postMessage(msg, transfer);
    });
  }

  private async read(infohash: string, file: number, offset: number, length: number): Promise<ArrayBuffer> {
    const ctx = this.open_.get(infohash);
    const source = ctx?.sourceFiles?.[file];
    if (source) return source.slice(offset, offset + length).arrayBuffer();
    if (this.memory && ctx) return this.readMemory(ctx, file, offset, length);
    const reply = await this.ask({ op: "read", id: this.nextStorage++, infohash, file, offset, length });
    if ("error" in reply) throw new Error(reply.error);
    return (reply as { data: ArrayBuffer }).data;
  }

  /** Assembles `[offset, offset + length)` of `file` from pieces held in memory. */
  private readMemory(ctx: Ctx, file: number, offset: number, length: number): ArrayBuffer {
    const out = new Uint8Array(length);
    const first = ctx.files[file].firstPiece;
    for (let at = 0; at < length; ) {
      const pos = offset + at;
      const local = Math.floor(pos / ctx.pieceLength);
      const piece = this.memory!.get(ctx.infohash, first + local);
      if (!piece) throw new Error(`piece ${first + local} is no longer held`);
      const from = pos - local * ctx.pieceLength;
      const n = Math.min(piece.byteLength - from, length - at);
      out.set(piece.subarray(from, from + n), at);
      at += n;
    }
    return out.buffer;
  }

  private onBroadcast(msg: Broadcast) {
    if (msg.type === "publish") {
      const reply = (m: Broadcast) => this.channel.postMessage(m);
      reply({ type: "accepted", id: msg.id });
      this.publish(msg.files, msg.name, (done, total) => reply({ type: "progress", id: msg.id, done, total })).then(
        (published) => reply({ type: "published", id: msg.id, published }),
        (error) => reply({ type: "failed", id: msg.id, message: String((error as Error)?.message ?? error) }),
      );
    } else if (msg.type === "seed") {
      this.channel.postMessage({ type: "accepted", id: msg.id } satisfies Broadcast);
      if (msg.torrent && msg.files) this.adopt(msg.torrent, msg.files);
      this.seedTo(msg.infohash, msg.origins, (origin) => this.channel.postMessage({ type: "seeded", id: msg.id, origin } satisfies Broadcast)).catch(
        (error) => this.channel.postMessage({ type: "failed", id: msg.id, message: String((error as Error)?.message ?? error) } satisfies Broadcast),
      );
    } else if (msg.type === "watch") {
      this.origins.set(msg.infohash, msg.origin);
      const known = this.swarms.has(msg.infohash);
      if (msg.nodes) this.nodeOrigins.set(msg.infohash, msg.nodes);
      if (msg.info) this.infos.set(msg.infohash, msg.info);
      if (msg.duration) this.durations.set(msg.infohash, msg.duration);
      if (msg.authorKey) this.authors.set(msg.infohash, msg.authorKey);
      this.swarm(msg.infohash).then((ctx) => {
        // A range request may have opened the swarm before this message arrived.
        if (known) for (const origin of msg.nodes ?? []) this.discoverNode(ctx, origin);
        if (msg.fetchAll) {
          ctx.swarm.setStreaming(false);
          this.pump(ctx);
        }
        this.publishState(ctx);
      }, () => undefined);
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
      pending.then((ctx) => this.open_.set(infohash, ctx), () => this.swarms.delete(infohash));
    }
    return pending;
  }

  private async open(infohash: string): Promise<Ctx> {
    const stored = this.memory
      ? { bits: null, torrent: null }
      : ((await this.ask({ op: "load", id: this.nextStorage++, infohash })) as { bits: ArrayBuffer | null; torrent: ArrayBuffer | null });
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
    const info = this.infos.get(infohash);
    if (!torrent && !info) throw new Error("Torrent not found");
    const seed = crypto.getRandomValues(new Uint32Array(1))[0];
    // From the post's info dictionary alone, piece layers come from peers' hash messages.
    const swarm = torrent
      ? new Swarm(torrent, false, stored.bits ? new Uint8Array(stored.bits) : undefined, true, seed, this.peerId)
      : new Swarm(info!, true, stored.bits ? new Uint8Array(stored.bits) : undefined, true, seed, this.peerId);
    if (!urls.length && info) urls = [`${origin}/media/${infohash}/`];
    if (swarm.infohash() !== infohash) throw new Error("Stored torrent has another infohash");
    // Bounded memory holds what playback needs, not a background copy of the whole torrent.
    if (this.memory) swarm.setReplicate(0);
    const ctx: Ctx = {
      infohash,
      swarm,
      files: swarm.files() as FileInfo[],
      pieceLength: swarm.pieceLength(),
      urls,
      waiters: new Map(),
      http: new Map(),
      sources: Array.from({ length: swarm.pieceCount() }, (_, p) => (swarm.havePiece(p) ? "stored" : null)),
      channels: new Map(),
      labels: new Map(),
      nodes: new Set(),
      browserPeers: new Set(),
      nodeOrigins: new Map(),
      published: new Set(),
    };
    const duration = this.durations.get(infohash);
    const durationFile = duration ? ctx.files.findIndex((f) => f.path === duration.path) : -1;
    if (duration && durationFile >= 0 && duration.ms > 0) swarm.setByterate(durationFile, (ctx.files[durationFile].length * 1000) / duration.ms);
    for (let i = 0; i < urls.length; i++) swarm.addWebSeed(now());
    this.pump(ctx);
    for (const nodeOrigin of [origin, ...(this.nodeOrigins.get(infohash) ?? [])]) this.discoverNode(ctx, nodeOrigin);
    // Cached nodes: reachable over WebRTC Direct even when every server is down.
    await this.contactsLoaded;
    for (const contact of this.contacts.values()) this.joinNode(ctx, contact);
    return ctx;
  }

  /** Learns a native node's contact from its server and joins it. */
  private discoverNode(ctx: Ctx, origin: string) {
    fetch(`${origin}/media/node.json`)
      .then((r) => (r.ok ? (r.json() as Promise<Contact>) : Promise.reject(new Error(`node.json ${r.status}`))))
      .then((contact) => this.joinNode(ctx, contact))
      .catch((error) => console.debug("node discovery", origin, error));
  }

  /** The one session to a node, shared by every torrent. */
  private session(contact: Contact, label: string): Promise<DirectSession> {
    let pending = this.sessions.get(contact.key);
    if (!pending) {
      if (this.connectionsOpen >= MAX_CONNECTIONS) return Promise.reject(new Error("Connection budget spent"));
      this.connectionsCreated++;
      this.connectionsOpen++;
      pending = DirectSession.connect(contact, label);
      this.sessions.set(contact.key, pending);
      const gone = () => {
        this.sessions.delete(contact.key);
        this.connectionsOpen--;
      };
      pending.then((s) => s.lost.then(gone), gone);
    }
    return pending;
  }

  async joinNode(ctx: Ctx, contact: Contact) {
    if (ctx.nodes.has(contact.key) || ctx.channels.size >= MAX_PEERS) return;
    ctx.nodes.add(contact.key);
    try {
      const label = `bt:${ctx.infohash}`;
      const session = await this.session(contact, label);
      const channel = await session.channel(label);
      this.stunNodes.set(contact.key, contact);
      if (!this.contacts.has(contact.key) || JSON.stringify(this.contacts.get(contact.key)) !== JSON.stringify(contact)) {
        this.contacts.set(contact.key, contact);
        cacheSet("contacts", [...this.contacts.values()]).catch(() => undefined);
      }
      const close = this.wire(ctx, channel, `node:${contact.key.slice(0, 8)}`, true, () => ctx.nodes.delete(contact.key));
      session.lost.then(close);
    } catch (error) {
      ctx.nodes.delete(contact.key);
      console.debug("node session", contact.key.slice(0, 8), error);
    }
  }

  /** Runs one wire session on a data channel. */
  /** Runs a wire session on `channel`; the returned function ends it. A closed
   * RTCPeerConnection fires no `close` on its channels, so session loss calls it too. */
  private wire(ctx: Ctx, channel: RTCDataChannel, label: string, server: boolean, onClose: () => void): () => void {
    const peer = ctx.swarm.addPeer(now(), server);
    ctx.channels.set(peer, channel);
    ctx.labels.set(peer, label);
    channel.bufferedAmountLowThreshold = BUFFER_LOW;
    channel.onmessage = (event) => {
      ctx.swarm.peerData(now(), peer, new Uint8Array(event.data as ArrayBuffer));
      this.pump(ctx);
    };
    channel.onbufferedamountlow = () => {
      ctx.swarm.setPeerBlocked(now(), peer, false);
      this.pump(ctx);
    };
    const closed = () => {
      if (ctx.channels.get(peer) !== channel) return;
      ctx.channels.delete(peer);
      onClose();
      ctx.swarm.peerClosed(now(), peer);
      this.pump(ctx);
    };
    channel.onclose = closed;
    this.pump(ctx);
    return closed;
  }

  /** STUN through up to two nodes this page already uses. */
  private get iceServers(): RTCIceServer[] {
    return [...this.stunNodes.values()].slice(0, 2).map((c) => ({ urls: c.addresses.map((a) => `stun:${a}`) }));
  }

  private get myPeer() {
    return hex(this.peerId);
  }

  /** `hm_signal` from a node: introductions, and offers or answers relayed from other browsers. */
  private onSignal(ctx: Ctx, nodePeer: number, payload: Uint8Array) {
    let msg: { [key: string]: BValue };
    try {
      msg = bdecode(payload) as { [key: string]: BValue };
    } catch {
      return;
    }
    const kind = text(msg.t);
    if (kind === "peers") {
      for (const entry of (msg.peers as { [key: string]: BValue }[]) ?? []) {
        const peer = hex(entry.id as Uint8Array);
        if (peer !== this.myPeer) this.meetBrowser(ctx, nodePeer, peer, entry.token as number);
      }
    } else if (kind === "offer") {
      this.answerBrowser(ctx, nodePeer, hex(msg.peer as Uint8Array), msg.from as number, msg.id as number, text(msg.sdp));
    } else if (kind === "answer") {
      // Only the browser the offer went to may answer it.
      const offer = this.offers.get(msg.id as number);
      if (!offer || offer.token !== msg.from) return;
      this.offers.delete(msg.id as number);
      offer.link.pc.setRemoteDescription({ type: "answer", sdp: text(msg.sdp) }).catch((e) => console.debug("answer", e));
    }
  }

  /** A node's `hm_dht` answer: the author's BEP 44 list, verified here. */
  private onDht(ctx: Ctx, payload: Uint8Array) {
    try {
      const msg = bdecode(payload) as { [key: string]: BValue };
      if (text(msg.t) !== "item" || msg.seq === undefined) return;
      const infohashes = verifyAuthorList(msg.k as Uint8Array, msg.seq as number, msg.v as Uint8Array, msg.sig as Uint8Array) as string[];
      ctx.authorList = { seq: msg.seq as number, infohashes };
    } catch (error) {
      ctx.authorListError = String((error as Error).message ?? error);
    }
  }

  private signal(ctx: Ctx, nodePeer: number, msg: { [key: string]: BValue | string }) {
    ctx.swarm.sendExtension(now(), nodePeer, "hm_signal", bencode(msg as BValue));
    this.pump(ctx);
  }

  private wireBrowser(ctx: Ctx, channel: RTCDataChannel, peer: string) {
    ctx.browserPeers.add(peer);
    const close = this.wire(ctx, channel, `browser:${peer.slice(-8)}`, false, () => ctx.browserPeers.delete(peer));
    this.browsers.get(peer)?.ended.then(close);
  }

  /** Joins an introduced browser: a new channel on an existing session, else an offer through the node. */
  private async meetBrowser(ctx: Ctx, nodePeer: number, peer: string, token: number) {
    if (ctx.browserPeers.has(peer) || ctx.channels.size >= MAX_PEERS) return;
    const label = `bt:${ctx.infohash}`;
    const existing = this.browsers.get(peer);
    if (existing && existing.pc.connectionState === "connected") {
      const channel = existing.pc.createDataChannel(label);
      channel.binaryType = "arraybuffer";
      ctx.browserPeers.add(peer);
      channel.addEventListener("open", () => this.wireBrowser(ctx, channel, peer), { once: true });
      return;
    }
    if (existing || this.connectionsOpen >= MAX_CONNECTIONS) return;
    const link = this.trackBrowser(new RTCPeerConnection({ iceServers: this.iceServers }), peer);
    const pc = link.pc;
    const channel = pc.createDataChannel(label);
    channel.binaryType = "arraybuffer";
    ctx.browserPeers.add(peer);
    channel.addEventListener("open", () => this.wireBrowser(ctx, channel, peer), { once: true });
    const id = this.nextOffer++;
    this.offers.set(id, { link, token });
    await pc.setLocalDescription(await pc.createOffer());
    await gathered(pc);
    this.signal(ctx, nodePeer, { t: "offer", to: token, id, sdp: pc.localDescription!.sdp });
  }

  private async answerBrowser(ctx: Ctx, nodePeer: number, peer: string, from: number, id: number, sdp: string) {
    if (this.browsers.has(peer) || this.connectionsOpen >= MAX_CONNECTIONS) return;
    const { pc } = this.trackBrowser(new RTCPeerConnection({ iceServers: this.iceServers }), peer);
    await pc.setRemoteDescription({ type: "offer", sdp });
    await pc.setLocalDescription(await pc.createAnswer());
    await gathered(pc);
    this.signal(ctx, nodePeer, { t: "answer", to: from, id, sdp: pc.localDescription!.sdp });
  }

  /** Routes the channels another browser opens to the swarm each one names. */
  private trackBrowser(pc: RTCPeerConnection, peer: string): BrowserLink {
    this.connectionsCreated++;
    this.connectionsOpen++;
    let resolveEnded!: () => void;
    const link: BrowserLink = { pc, peer, ended: new Promise<void>((r) => (resolveEnded = r)), end: () => undefined };
    this.browsers.set(link.peer, link);
    link.pc.ondatachannel = (event) => {
      const channel = event.channel;
      channel.binaryType = "arraybuffer";
      const ctx = this.open_.get(channel.label.startsWith("bt:") ? channel.label.slice(3) : "");
      if (!ctx) return channel.close();
      const start = () => this.wireBrowser(ctx, channel, link.peer);
      if (channel.readyState === "open") start();
      else channel.addEventListener("open", start, { once: true });
    };
    const end = () => {
      if (this.browsers.get(link.peer) !== link) return;
      this.browsers.delete(link.peer);
      this.connectionsOpen--;
      for (const [id, offer] of this.offers) if (offer.link === link) this.offers.delete(id);
      link.pc.close();
      resolveEnded();
      for (const ctx of this.open_.values()) ctx.browserPeers.delete(link.peer);
    };
    link.end = end;
    link.pc.addEventListener("connectionstatechange", () => {
      if (["failed", "closed", "disconnected"].includes(link.pc.connectionState)) end();
    });
    // A session that never connects (an offer nobody answered) is given up.
    setTimeout(() => {
      if (link.pc.connectionState !== "connected") end();
    }, 15000);
    return link;
  }

  private send(ctx: Ctx, peer: number, data: Uint8Array) {
    const channel = ctx.channels.get(peer);
    if (!channel || channel.readyState !== "open") return;
    for (let at = 0; at < data.length; at += SEND_CHUNK) channel.send(data.subarray(at, Math.min(at + SEND_CHUNK, data.length)) as Uint8Array<ArrayBuffer>);
    if (channel.bufferedAmount > BUFFER_HIGH) ctx.swarm.setPeerBlocked(now(), peer, true);
  }

  private fileOfPiece(ctx: Ctx, piece: number): number {
    let lo = 0;
    let hi = ctx.files.length - 1;
    while (lo < hi) {
      const mid = (lo + hi + 1) >> 1;
      if (ctx.files[mid].firstPiece <= piece && ctx.files[mid].pieces > 0) lo = mid;
      else if (ctx.files[mid].firstPiece > piece) hi = mid - 1;
      else lo = mid;
    }
    return lo;
  }

  private label(ctx: Ctx, source: string): string {
    return source.startsWith("peer:") ? ctx.labels.get(Number(source.slice(5))) ?? source : source;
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
      case "send":
        this.send(ctx, ev.peer, ev.data);
        break;
      case "close": {
        const channel = ctx.channels.get(ev.peer);
        ctx.channels.delete(ev.peer);
        channel?.close();
        break;
      }
      case "read": {
        const file = this.fileOfPiece(ctx, ev.piece);
        const offset = (ev.piece - ctx.files[file].firstPiece) * ctx.pieceLength + ev.begin;
        this.read(ctx.infohash, file, offset, ev.length).then((data) => {
          ctx.swarm.blockRead(now(), ev.peer, ev.piece, ev.begin, new Uint8Array(data));
          this.pump(ctx);
        }, (error) => console.warn("read for upload", error));
        break;
      }
      case "piece": {
        const data = ev.data as Uint8Array;
        if (this.memory) {
          for (const [infohash, piece] of this.memory.put(ctx.infohash, ev.piece, data)) {
            const owner = this.open_.get(infohash);
            if (!owner) continue;
            owner.swarm.forgetPiece(now(), piece);
            owner.sources[piece] = null;
            if (owner !== ctx) this.pump(owner);
          }
        } else {
          this.storage.postMessage(
            { op: "write", infohash: ctx.infohash, file: ev.file, offset: ev.offset, data: data.buffer as ArrayBuffer } satisfies StorageRequest,
            [data.buffer],
          );
        }
        const source = this.label(ctx, ev.source);
        ctx.sources[ev.piece] = source;
        for (const resolve of ctx.waiters.get(ev.piece) ?? []) resolve();
        ctx.waiters.delete(ev.piece);
        this.channel.postMessage({ type: "piece", infohash: ctx.infohash, piece: ev.piece, source } satisfies Broadcast);
        this.scheduleSave(ctx);
        break;
      }
      case "extension":
        if (ev.name === "hm_signal" && ctx.labels.get(ev.peer)?.startsWith("node:")) this.onSignal(ctx, ev.peer, ev.payload);
        if (ev.name === "hm_dht" && ctx.labels.get(ev.peer)?.startsWith("node:")) this.onDht(ctx, ev.payload);
        break;
      case "peerSeed":
        this.reportSeeded(ctx);
        break;
      case "peerReady": {
        // Ask the first node that speaks hm_dht for the author's list.
        const author = this.authors.get(ctx.infohash);
        if (author && !ctx.authorList && (ev.extensions as string[]).includes("hm_dht") && ctx.labels.get(ev.peer)?.startsWith("node:")) {
          const k = Uint8Array.from(author.match(/../g)!.map((b) => Number.parseInt(b, 16)));
          ctx.swarm.sendExtension(now(), ev.peer, "hm_dht", bencode({ t: "get", k }));
        }
        break;
      }
      case "hashFailed":
        console.warn(`piece ${ev.piece} from ${ev.source} failed verification`);
        break;
    }
  }

  private scheduleSave(ctx: Ctx) {
    if (ctx.saveTimer || this.memory) return;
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

  /** The state of an open swarm, synchronously: peers, each piece's source, and what was served. */
  snapshot(infohash: string) {
    const ctx = this.open_.get(infohash);
    if (!ctx) return undefined;
    const peers: PeerView[] = (ctx.swarm.peerStats() as any[]).map((p) => ({ id: p.id, label: ctx.labels.get(p.id) ?? `peer:${p.id}`, downloaded: p.downloaded, uploaded: p.uploaded, pieces: p.pieces }));
    return {
      peers,
      sources: ctx.sources.slice(),
      served: { ranges: this.served.ranges.slice(), bytes: this.served.bytes },
      connections: this.connectionsCreated,
      connectionsOpen: this.connectionsOpen,
      storage: this.memory ? "memory" : "opfs",
      authorList: ctx.authorList,
      authorListError: ctx.authorListError,
    };
  }

  /** Every open swarm in brief, for diagnostics. */
  summary() {
    return [...this.open_.values()].map((ctx) => ({
      infohash: ctx.infohash,
      seeding: !!ctx.sourceFiles,
      peers: (ctx.swarm.peerStats() as any[]).map((p) => `${ctx.labels.get(p.id) ?? p.id} ${p.pieces}/${ctx.swarm.pieceCount()} up ${p.uploaded}`),
      nodes: [...ctx.nodeOrigins.values()],
      published: [...ctx.published],
    }));
  }

  publishState(ctx: Ctx) {
    const peers: PeerView[] = (ctx.swarm.peerStats() as any[]).map((p) => ({ id: p.id, label: ctx.labels.get(p.id) ?? `peer:${p.id}`, downloaded: p.downloaded, uploaded: p.uploaded, pieces: p.pieces }));
    this.channel.postMessage({ type: "state", infohash: ctx.infohash, pieceCount: ctx.swarm.pieceCount(), sources: ctx.sources, peers } satisfies Broadcast);
  }
}
