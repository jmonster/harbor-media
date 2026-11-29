/// <reference lib="webworker" />
/**
 * Piece storage in OPFS through synchronous access handles: positioned reads
 * and writes cost only the bytes moved. One directory per infohash, one OPFS
 * file per torrent file, and `have` holding the verified bitfield. Messages
 * are handled strictly in arrival order, so a read issued after a write sees it.
 */
export type StorageRequest =
  | { op: "write"; infohash: string; file: number; offset: number; data: ArrayBuffer }
  | { op: "read"; id: number; infohash: string; file: number; offset: number; length: number }
  | { op: "saveHave"; infohash: string; bits: ArrayBuffer; torrent?: ArrayBuffer }
  | { op: "load"; id: number; infohash: string }
  | { op: "drop"; id: number; infohash: string }
  | { op: "probe"; id: number };
export type StorageReply =
  | { id: number; data: ArrayBuffer }
  | { id: number; bits: ArrayBuffer | null; torrent: ArrayBuffer | null }
  | { id: number; error: string };

type Handle = { read(b: Uint8Array, o: { at: number }): number; write(b: Uint8Array, o: { at: number }): number; flush(): void; close(): void; truncate(n: number): void };

const handles = new Map<string, Promise<Handle>>();
let root: Promise<FileSystemDirectoryHandle> | undefined;

async function dir(infohash: string) {
  root ??= navigator.storage.getDirectory();
  return (await root).getDirectoryHandle(infohash, { create: true });
}

function handle(infohash: string, name: string): Promise<Handle> {
  const key = `${infohash}/${name}`;
  let h = handles.get(key);
  if (!h) {
    h = (async () => {
      const file = await (await dir(infohash)).getFileHandle(name, { create: true });
      return (await (file as any).createSyncAccessHandle()) as Handle;
    })();
    handles.set(key, h);
  }
  return h;
}

async function readWhole(infohash: string, name: string): Promise<ArrayBuffer | null> {
  const h = await handle(infohash, name);
  const size = (h as any).getSize() as number;
  if (!size) return null;
  const buf = new Uint8Array(size);
  h.read(buf, { at: 0 });
  return buf.buffer;
}

async function writeWhole(infohash: string, name: string, data: ArrayBuffer) {
  const h = await handle(infohash, name);
  h.truncate(0);
  h.write(new Uint8Array(data), { at: 0 });
  h.flush();
}

async function handleMessage(msg: StorageRequest) {
  switch (msg.op) {
    case "write": {
      const h = await handle(msg.infohash, String(msg.file));
      h.write(new Uint8Array(msg.data), { at: msg.offset });
      return;
    }
    case "read": {
      const h = await handle(msg.infohash, String(msg.file));
      const buf = new Uint8Array(msg.length);
      const n = h.read(buf, { at: msg.offset });
      if (n !== msg.length) throw new Error(`short read: ${n} of ${msg.length}`);
      postMessage({ id: msg.id, data: buf.buffer } satisfies StorageReply, [buf.buffer]);
      return;
    }
    case "saveHave":
      await writeWhole(msg.infohash, "have", msg.bits);
      if (msg.torrent) await writeWhole(msg.infohash, "torrent", msg.torrent);
      return;
    case "load": {
      const bits = await readWhole(msg.infohash, "have");
      const torrent = await readWhole(msg.infohash, "torrent");
      postMessage({ id: msg.id, bits, torrent } satisfies StorageReply);
      return;
    }
    case "probe": {
      // OPFS with synchronous access handles, or an error (private sessions in WebKit and Firefox have none).
      root ??= navigator.storage.getDirectory();
      const probe = await (await root).getDirectoryHandle(".probe", { create: true });
      const file = await probe.getFileHandle("probe", { create: true });
      const h = (await (file as any).createSyncAccessHandle()) as Handle;
      h.write(new Uint8Array(1), { at: 0 });
      h.close();
      await (await root).removeEntry(".probe", { recursive: true });
      postMessage({ id: msg.id, data: new ArrayBuffer(0) } satisfies StorageReply);
      return;
    }
    case "drop": {
      for (const [key, h] of handles) if (key.startsWith(msg.infohash + "/")) { (await h).close(); handles.delete(key); }
      root ??= navigator.storage.getDirectory();
      await (await root).removeEntry(msg.infohash, { recursive: true }).catch(() => undefined);
      postMessage({ id: msg.id, data: new ArrayBuffer(0) } satisfies StorageReply);
      return;
    }
  }
}

let chain: Promise<void> = Promise.resolve();
self.onmessage = (event: MessageEvent<StorageRequest>) => {
  const msg = event.data;
  chain = chain.then(() => handleMessage(msg)).catch((error) => {
    if ("id" in msg) postMessage({ id: msg.id, error: String(error?.message ?? error) } satisfies StorageReply);
    else console.error("storage", error);
  });
};
