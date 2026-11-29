/**
 * The bundle Harbor's web app loads (`/hm/harbor-media.js`): it starts the
 * browser node and sets `globalThis.harborMedia`, which Harbor's code calls to
 * publish media, seed it to its servers until "Published", and play posts.
 */
import { startHarborMedia } from "./client";
import init, { infohashOf } from "./wasm/hm_wasm.js";
import type { Published } from "./owner";

const base = new URL(".", import.meta.url).pathname;

const ready = init({ module_or_path: `${base}hm_wasm_bg.wasm` }).then(() =>
  startHarborMedia({
    worker: "/hm-sw.js",
    storage: `${base}storage.js`,
    wasm: `${base}hm_wasm_bg.wasm`,
    hasher: `${base}hasher.js`,
  }),
);

const api = {
  ready: ready.then(() => true),
  /** Hashes files into a torrent and seeds them (through the tab that owns connections when it is another). */
  async publish(files: File[], name: string, onProgress?: (done: number, total: number) => void): Promise<Published> {
    return (await ready).publish(files, name, onProgress);
  },
  /** Seeds to each server's node; `onPublished(origin)` once that node holds every piece. */
  async seedTo(infohash: string, origins: string[], onPublished: (origin: string) => void) {
    await (await ready).seedTo(infohash, origins, onPublished);
  },
  /** Opens a post's swarm; the player then plays `mediaUrl(infohash, path)`. */
  async watch(watch: { infohash: string; origin: string; info?: Uint8Array; authorKey?: string; duration?: { path: string; ms: number } }) {
    (await ready).watch(watch);
  },
  infohashOf(info: Uint8Array): string {
    return infohashOf(info);
  },
  mediaUrl(infohash: string, path: string) {
    return `/media/${infohash}/${path.split("/").map(encodeURIComponent).join("/")}`;
  },
  snapshot(infohash: string) {
    return undefined as unknown;
  },
  /** Prints, for each video open in this browser, where its pieces came from and one table row per peer. */
  report() {
    console.log("harbor-media is still starting");
  },
};

const SOURCE_NAMES: Record<string, string> = {
  browser: "from other browsers (WebRTC)",
  node: "from servers' seeders (WebRTC)",
  web: "from servers over HTTP",
  mixed: "from several sources",
  stored: "from this device's own file",
  missing: "not fetched yet",
};
const megabytes = (bytes: number) => Number((bytes / 1e6).toFixed(1));

ready.then((started) => {
  api.report = () => {
    const owner = started.owner();
    if (!owner) return console.log("Another tab of this browser holds the connections; run harborMedia.report() there.");
    const swarms = owner.summary();
    if (!swarms.length) return console.log("No video is open in this browser yet.");
    for (const { infohash, seeding } of swarms) {
      const { sources, peers } = owner.snapshot(infohash)!;
      const counts: Record<string, number> = {};
      for (const source of sources) {
        const kind = source ? source.split(":")[0] : "missing";
        counts[kind] = (counts[kind] ?? 0) + 1;
      }
      const parts = Object.keys(SOURCE_NAMES).filter((kind) => counts[kind]).map((kind) => `${counts[kind]} ${SOURCE_NAMES[kind]}`);
      console.log(`Video ${infohash.slice(0, 8)}${seeding ? " (this browser posted it)" : ""}: ${sources.length} pieces: ${parts.join(", ")}`);
      console.table(peers.map((p) => ({
        Peer: p.label.startsWith("browser:") ? "another browser" : p.label.startsWith("node:") ? "server's seeder" : p.label,
        Id: p.label.split(":")[1] ?? "",
        "Pieces it has": `${p.pieces} of ${sources.length}`,
        "MB received from it": megabytes(p.downloaded),
        "MB sent to it": megabytes(p.uploaded),
      })));
    }
  };
  api.snapshot = (infohash: string) => started.owner()?.snapshot(infohash);
  (api as any).state = () => ({ owner: !!started.owner(), swarms: started.owner()?.summary(), requests: started.requests() });
});
(globalThis as any).harborMedia = api;
