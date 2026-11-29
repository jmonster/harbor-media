/// <reference lib="webworker" />
/**
 * Hashes files for publishing (BEP 52 Merkle trees) off the main thread,
 * reading each File in slices so a 2 GB video never sits in memory.
 */
import init, { Hasher } from "./wasm/hm_wasm.js";

export type HashRequest = { wasm: string; pieceLength: number; files: File[] };
export type HashReply =
  | { type: "progress"; done: number; total: number }
  | { type: "done"; entries: { name: string; root: Uint8Array; length: number; layer: Uint8Array }[] }
  | { type: "error"; message: string };

const SLICE = 8 << 20;

self.onmessage = async (event: MessageEvent<HashRequest>) => {
  const { wasm, pieceLength, files } = event.data;
  try {
    await init({ module_or_path: wasm });
    const total = files.reduce((n, f) => n + f.size, 0);
    let done = 0;
    const entries = [];
    for (const file of files) {
      const hasher = new Hasher(pieceLength);
      for (let at = 0; at < file.size; at += SLICE) {
        hasher.update(new Uint8Array(await file.slice(at, Math.min(at + SLICE, file.size)).arrayBuffer()));
        done += Math.min(SLICE, file.size - at);
        postMessage({ type: "progress", done, total } satisfies HashReply);
      }
      entries.push({ name: file.name, ...(hasher.finish() as { root: Uint8Array; length: number; layer: Uint8Array }) });
    }
    postMessage({ type: "done", entries } satisfies HashReply);
  } catch (error) {
    postMessage({ type: "error", message: String((error as Error)?.message ?? error) } satisfies HashReply);
  }
};
