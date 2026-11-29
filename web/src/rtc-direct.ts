/**
 * WebRTC Direct to a native node, without signaling: the browser builds the
 * node's ICE-lite answer itself from a cached contact and pins the node's DTLS
 * certificate; its own offer stays untouched. The node's ICE username fragment
 * carries the browser's certificate fingerprint and ICE password (see
 * `crates/hm-net/src/webrtc_direct.rs`). Ported from Pixel Brite's
 * `lan-direct.ts`.
 */

/** A native node as the browser caches it. */
export type Contact = { key: string; fingerprint: string; addresses: string[] };

const VERSION = 1;
const MIN_PASSWORD = 22;
const MAX_UFRAG = 256;
const ICE_CHARS = /^[A-Za-z0-9+/]+$/;
export const CONNECT_TIMEOUT_MS = 5000;

export type OfferDetails = { password: string; fingerprint: Uint8Array; mid: string };

/** The ICE password, DTLS fingerprint and media ID of the browser's own offer. */
export function offerDetails(sdp: string): OfferDetails {
  const value = (prefix: string) => {
    const line = sdp.split(/\r?\n/).find((entry) => entry.startsWith(prefix));
    if (!line) throw new Error(`The browser's offer has no ${prefix.slice(2, -1)}`);
    return line.slice(prefix.length).trim();
  };
  const fingerprint = value("a=fingerprint:sha-256 ").split(":").map((byte) => Number.parseInt(byte, 16));
  if (fingerprint.length !== 32 || fingerprint.some((b) => !Number.isInteger(b) || b < 0 || b > 255))
    throw new Error("The browser's DTLS fingerprint is not SHA-256");
  return { password: value("a=ice-pwd:"), fingerprint: Uint8Array.from(fingerprint), mid: value("a=mid:") };
}

function base64(bytes: Uint8Array) {
  let binary = "";
  for (const byte of bytes) binary += String.fromCharCode(byte);
  return btoa(binary).replace(/=+$/, "");
}

/** The node's ICE username fragment: `base64(version ‖ fingerprint)` then the browser's ICE password. */
export function directUfrag(fingerprint: Uint8Array, password: string): string {
  if (fingerprint.length !== 32 || !ICE_CHARS.test(password) || password.length < MIN_PASSWORD) throw new Error("This browser cannot form a WebRTC Direct fragment");
  const fixed = new Uint8Array(33);
  fixed[0] = VERSION;
  fixed.set(fingerprint, 1);
  const ufrag = base64(fixed) + password;
  if (ufrag.length > MAX_UFRAG) throw new Error("This browser's ICE password is too long");
  return ufrag;
}

/** The node's answer, built locally: ICE-lite, its pinned fingerprint and every cached address. */
export function directAnswer(mid: string, ufrag: string, fingerprint: string, addresses: string[]): string {
  const candidates = addresses.flatMap((address, index) => {
    const sep = address.lastIndexOf(":");
    const host = address.slice(0, sep);
    const port = Number(address.slice(sep + 1));
    if (sep < 1 || !/^\d{1,3}(?:\.\d{1,3}){3}$/.test(host) || !Number.isInteger(port) || port < 1 || port > 65535) return [];
    return [`a=candidate:${index + 1} 1 UDP ${2130706431 - index} ${host} ${port} typ host`];
  });
  if (!candidates.length) throw new Error("No usable address for this node");
  return [
    "v=0", "o=- 0 0 IN IP4 0.0.0.0", "s=-", "t=0 0", "a=ice-lite", `a=group:BUNDLE ${mid}`,
    "m=application 9 UDP/DTLS/SCTP webrtc-datachannel", "c=IN IP4 0.0.0.0", `a=mid:${mid}`,
    `a=ice-ufrag:${ufrag}`, `a=ice-pwd:${ufrag}`, `a=fingerprint:${fingerprint}`, "a=setup:passive",
    "a=sctp-port:5000", "a=max-message-size:262144", ...candidates, "a=end-of-candidates", "",
  ].join("\r\n");
}

/** One session per native node; every torrent shared with it opens a channel on it. */
export class DirectSession {
  readonly lost: Promise<void>;
  private closed = false;

  private constructor(readonly contact: Contact, private readonly pc: RTCPeerConnection, private first: RTCDataChannel | undefined) {
    this.lost = new Promise<void>((resolve) => {
      const changed = () => {
        if (["failed", "closed", "disconnected"].includes(pc.connectionState)) resolve();
      };
      pc.addEventListener("connectionstatechange", changed);
    }).then(() => this.close());
  }

  /** Connects, opening the first channel with `label` (the offer needs one). */
  static async connect(contact: Contact, label: string, timeoutMs = CONNECT_TIMEOUT_MS): Promise<DirectSession> {
    // Host candidates suffice: the node learns the browser's address from its checks.
    const pc = new RTCPeerConnection({ iceServers: [] });
    try {
      const first = pc.createDataChannel(label);
      first.binaryType = "arraybuffer";
      const offer = await pc.createOffer();
      await pc.setLocalDescription(offer);
      const details = offerDetails(pc.localDescription?.sdp || offer.sdp || "");
      const ufrag = directUfrag(details.fingerprint, details.password);
      await pc.setRemoteDescription({ type: "answer", sdp: directAnswer(details.mid, ufrag, contact.fingerprint, contact.addresses) });
      await opened(first, pc, timeoutMs);
      return new DirectSession(contact, pc, first);
    } catch (error) {
      pc.close();
      throw error;
    }
  }

  /** A channel for `label`: the first one if it matches, else a new one. */
  async channel(label: string, timeoutMs = CONNECT_TIMEOUT_MS): Promise<RTCDataChannel> {
    if (this.closed) throw new Error("The session closed");
    if (this.first?.label === label) {
      const first = this.first;
      this.first = undefined;
      return first;
    }
    const channel = this.pc.createDataChannel(label);
    channel.binaryType = "arraybuffer";
    await opened(channel, this.pc, timeoutMs);
    return channel;
  }

  get isClosed() {
    return this.closed;
  }

  close() {
    if (this.closed) return;
    this.closed = true;
    this.pc.close();
  }
}

function opened(channel: RTCDataChannel, pc: RTCPeerConnection, timeoutMs: number): Promise<void> {
  if (channel.readyState === "open") return Promise.resolve();
  return new Promise<void>((resolve, reject) => {
    const timer = setTimeout(() => done(new Error("The node did not answer")), timeoutMs);
    const failed = () => {
      if (pc.connectionState === "failed") done(new Error("The session failed"));
    };
    const closed = () => done(new Error("The channel closed"));
    const done = (error?: Error) => {
      clearTimeout(timer);
      channel.removeEventListener("open", ok);
      channel.removeEventListener("close", closed);
      pc.removeEventListener("connectionstatechange", failed);
      if (error) reject(error);
      else resolve();
    };
    const ok = () => done();
    channel.addEventListener("open", ok);
    channel.addEventListener("close", closed);
    pc.addEventListener("connectionstatechange", failed);
  });
}
