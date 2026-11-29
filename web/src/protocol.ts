/** Messages between the service worker, the owner window, pages and the storage worker. */

/** Service worker → owner, on a MessagePort per range request. */
export type RangeOpen = { type: "open"; infohash: string; path: string; start: number; end: number | null };
/** Owner → service worker. */
export type RangeReply =
  | { type: "head"; length: number; mime: string }
  | { type: "chunk"; data: ArrayBuffer }
  | { type: "end" }
  | { type: "error"; status: number; message: string };
/** Service worker → owner after `head`. */
export type RangeControl = { type: "pull" } | { type: "cancel" };

/** Pages ↔ owner on the `harbor-media` BroadcastChannel. */
export type Broadcast =
  | { type: "playhead"; infohash: string; path: string; time: number; duration: number }
  | {
      type: "watch";
      infohash: string;
      origin: string;
      nodes?: string[];
      fetchAll?: boolean;
      /** The info dictionary from a signed post: the swarm opens from it when no `.torrent` is reachable. */
      info?: Uint8Array;
      /** The post author's Ed25519 key (hex): the owner checks their BEP 44 list through a node. */
      authorKey?: string;
      /** Duration of a file, from the post, so deadlines are right before the player knows it. */
      duration?: { path: string; ms: number };
    }
  /** A window became the owner: pages say again what they watch, and resend what they asked it to do. */
  | { type: "owner-ready" }
  /** A page that does not own connections asks the owner to hash and seed files it picked. */
  | { type: "publish"; id: string; files: File[]; name: string }
  /** ...and to seed a published torrent to servers' nodes; `torrent` and `files` let a new owner take over. */
  | { type: "seed"; id: string; infohash: string; origins: string[]; torrent?: Uint8Array; files?: File[] }
  /** Owner → page, for `publish` and `seed` requests by id. */
  | { type: "accepted"; id: string }
  | { type: "progress"; id: string; done: number; total: number }
  | { type: "published"; id: string; published: { infohash: string; info: Uint8Array; torrent: Uint8Array; files: string[] } }
  | { type: "seeded"; id: string; origin: string }
  | { type: "failed"; id: string; message: string }
  | { type: "piece"; infohash: string; piece: number; source: string }
  | { type: "state"; infohash: string; pieceCount: number; sources: (string | null)[]; peers: PeerView[] };
export type Watch = Extract<Broadcast, { type: "watch" }>;

export type PeerView = { id: number; label: string; downloaded: number; uploaded: number; pieces: number };

export const CHANNEL = "harbor-media";
export const OWNER_LOCK = "harbor-media-owner";

export function mimeFor(path: string): string {
  const ext = path.slice(path.lastIndexOf(".") + 1).toLowerCase();
  return (
    {
      mp4: "video/mp4", m4v: "video/mp4", webm: "video/webm", mov: "video/quicktime", mkv: "video/x-matroska",
      mp3: "audio/mpeg", m4a: "audio/mp4", aac: "audio/mp4", opus: "audio/ogg", ogg: "audio/ogg", flac: "audio/flac",
    } as Record<string, string>
  )[ext] ?? "application/octet-stream";
}
