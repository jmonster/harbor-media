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
  /** Hashes files into a torrent and seeds them from this tab. */
  async publish(files: File[], name: string, onProgress?: (done: number, total: number) => void): Promise<Published> {
    const started = await ready;
    const owner = started.owner();
    if (!owner) throw new Error("Publish from the tab that owns connections");
    return owner.publish(files, name, onProgress);
  },
  /** Seeds to each server's node; `onPublished(origin)` once that node holds every piece. */
  async seedTo(infohash: string, origins: string[], onPublished: (origin: string) => void) {
    const owner = (await ready).owner();
    if (!owner) throw new Error("Seed from the tab that owns connections");
    await owner.seedTo(infohash, origins, onPublished);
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
};
ready.then((started) => {
  api.snapshot = (infohash: string) => started.owner()?.snapshot(infohash);
});
(globalThis as any).harborMedia = api;
