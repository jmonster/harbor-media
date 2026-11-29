/** Bencoding for extension messages: byte strings decode to Uint8Array, dictionary keys to strings. */
export type BValue = number | Uint8Array | BValue[] | { [key: string]: BValue };

const enc = new TextEncoder();
const dec = new TextDecoder();

export function bencode(value: BValue | string): Uint8Array {
  const parts: Uint8Array[] = [];
  const put = (v: BValue | string) => {
    if (typeof v === "number") parts.push(enc.encode(`i${Math.trunc(v)}e`));
    else if (typeof v === "string") put(enc.encode(v));
    else if (v instanceof Uint8Array) {
      parts.push(enc.encode(`${v.length}:`), v);
    } else if (Array.isArray(v)) {
      parts.push(enc.encode("l"));
      v.forEach(put);
      parts.push(enc.encode("e"));
    } else {
      parts.push(enc.encode("d"));
      for (const key of Object.keys(v).sort()) {
        put(key);
        put(v[key]);
      }
      parts.push(enc.encode("e"));
    }
  };
  put(value);
  const out = new Uint8Array(parts.reduce((n, p) => n + p.length, 0));
  let at = 0;
  for (const p of parts) {
    out.set(p, at);
    at += p.length;
  }
  return out;
}

export function bdecode(bytes: Uint8Array): BValue {
  let at = 0;
  const until = (ch: number) => {
    const end = bytes.indexOf(ch, at);
    if (end < 0) throw new Error("bencode: truncated");
    const text = dec.decode(bytes.subarray(at, end));
    at = end + 1;
    return text;
  };
  const value = (depth: number): BValue => {
    if (depth > 32) throw new Error("bencode: too deep");
    const c = bytes[at];
    if (c === 0x69) {
      at++;
      return Number(until(0x65));
    }
    if (c === 0x6c) {
      at++;
      const list: BValue[] = [];
      while (bytes[at] !== 0x65) list.push(value(depth + 1));
      at++;
      return list;
    }
    if (c === 0x64) {
      at++;
      const dict: { [key: string]: BValue } = {};
      while (bytes[at] !== 0x65) {
        const key = dec.decode(value(depth + 1) as Uint8Array);
        dict[key] = value(depth + 1);
      }
      at++;
      return dict;
    }
    if (c >= 0x30 && c <= 0x39) {
      const len = Number(until(0x3a));
      if (at + len > bytes.length) throw new Error("bencode: truncated");
      const out = bytes.slice(at, at + len);
      at += len;
      return out;
    }
    throw new Error("bencode: unexpected byte");
  };
  return value(0);
}

export const text = (v: BValue | undefined) => (v instanceof Uint8Array ? dec.decode(v) : "");
export const hex = (v: Uint8Array) => Array.from(v, (b) => b.toString(16).padStart(2, "0")).join("");
