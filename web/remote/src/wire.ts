import {b64, concat, display, equal, json, object, pack, record, requireThat, text, unb64, view} from "./bytes.js";
import type {Ciphers} from "./noise.js";

export const zero = new Uint8Array(8);
const chunkSize = 61440;
const maxMessage = 8388608;
const sizes: Record<number, [number, number]> = {
  1: [10, 8202], 2: [18, 145], 3: [8, 8], 4: [8, 8], 5: [2, 129], 6: [1, 9793],
  7: [24, 24], 8: [32, 32], 9: [8, 8], 10: [112, 112], 11: [64, 64], 12: [24, 61463],
  13: [64, 96], 14: [48, 48], 15: [24, 61463], 16: [0, 0]
};

export function label(value: string) {
  requireThat(display(value));
  const bytes = new TextEncoder().encode(value);
  return concat(Uint8Array.of(bytes.length), bytes);
}

class Reader {
  private offset = 0;
  constructor(private bytes: Uint8Array<ArrayBuffer>) {}
  take(count: number) {
    requireThat(this.offset + count <= this.bytes.length);
    const part = this.bytes.subarray(this.offset, this.offset + count);
    this.offset += count;
    return part;
  }
  byte() { return this.take(1)[0]; }
  u64() { return view(this.take(8)).getBigUint64(0); }
  label() {
    const value = text(this.take(this.byte()));
    requireThat(display(value));
    return value;
  }
  end() { requireThat(this.offset === this.bytes.length); }
}

export const frame = (kind: number, to: Uint8Array<ArrayBuffer>, payload: Uint8Array<ArrayBuffer> = new Uint8Array()) =>
  concat(Uint8Array.of(kind), zero, to, payload);

export function splitFrame(bytes: Uint8Array<ArrayBuffer>) {
  const reader = new Reader(bytes);
  const kind = reader.byte();
  const from = reader.take(8);
  const to = reader.take(8);
  const payload = bytes.subarray(17);
  const [min, max] = sizes[kind] ?? [1, 0];
  requireThat(payload.length >= min && payload.length <= max);
  return {kind, from, to, payload};
}

export function phoneFrame(bytes: Uint8Array<ArrayBuffer>, endpoint?: Uint8Array<ArrayBuffer>) {
  const f = splitFrame(bytes);
  const relay = [6, 7, 9].includes(f.kind);
  requireThat((relay || [11, 12, 14, 15, 16].includes(f.kind)) && equal(f.from, zero) === relay);
  requireThat(endpoint ? equal(f.to, endpoint) : f.kind === 7 && !equal(f.to, zero));
  if (f.kind === 9) requireThat(!equal(f.payload, zero));
  return f;
}

export function lease(payload: Uint8Array<ArrayBuffer>, expiry: number) {
  const r = new Reader(payload);
  const checked = r.u64(), deadline = r.u64(), renew = r.u64();
  r.end();
  requireThat(checked < deadline && deadline <= checked + 90000n && deadline <= BigInt(Math.floor(expiry * 1000)));
  requireThat(renew === 0n || renew === checked + 60000n);
  return {checked, deadline, renew};
}

export type Host = {endpoint: Uint8Array<ArrayBuffer>; machine: string; label: string};
export function hosts(payload: Uint8Array<ArrayBuffer>): Host[] {
  const r = new Reader(payload);
  const count = r.byte();
  requireThat(count <= 64);
  let last = 0n;
  const result = Array.from({length: count}, () => {
    const endpoint = r.take(8);
    const current = view(endpoint).getBigUint64(0);
    requireThat(current > last);
    last = current;
    return {endpoint, machine: b64(r.take(16)), label: r.label()};
  });
  r.end();
  return result;
}

export function offer(link: string, origin: string, relay: string, now = Date.now()) {
  const prefix = origin + "/#pair=";
  requireThat(origin && relay && link.startsWith(prefix));
  const r = new Reader(unb64(link.slice(prefix.length)));
  requireThat(r.byte() === 1);
  const id = r.take(16), psk = r.take(32), expiry = r.u64(), key = r.take(32), endpoint = r.take(8);
  const url = r.take(view(r.take(2)).getUint16(0));
  const name = r.label();
  r.end();
  requireThat(url.every(byte => byte >= 33 && byte <= 126) && text(url) === relay && !equal(endpoint, zero));
  requireThat(BigInt(Math.floor(now / 1000)) < expiry);
  return {id, psk, expiry, key, endpoint, name};
}

export type Message = Record<string, unknown>;
type PartialMessage = {parts: Uint8Array<ArrayBuffer>[]; size: number; timer: ReturnType<typeof setTimeout>};
export class Transport {
  private sendId = 0;
  private incoming = 0;
  private partial = new Map<number, PartialMessage>();
  private ended = false;

  constructor(private keys: Ciphers, private emit: (bytes: Uint8Array<ArrayBuffer>) => Promise<void>,
              private onError: (code: string) => void) {}

  async send(message: Message) {
    const bytes = pack(message);
    requireThat(!this.ended && bytes.length <= maxMessage && this.sendId < 0xffffffff);
    const id = this.sendId++;
    for (let offset = 0, index = 0; offset < bytes.length; offset += chunkSize, index++) {
      const header = new Uint8Array(7);
      view(header).setUint32(0, id);
      view(header).setUint16(4, index);
      header[6] = Number(offset + chunkSize >= bytes.length);
      const ciphertext = await this.keys.send.encrypt(concat(header, bytes.subarray(offset, offset + chunkSize)));
      if (this.ended) return;
      await this.emit(ciphertext);
    }
  }

  private drop(id: number) {
    const partial = this.partial.get(id);
    if (partial) clearTimeout(partial.timer);
    this.partial.delete(id);
  }

  close() {
    this.ended = true;
    for (const id of this.partial.keys()) this.drop(id);
  }

  async receive(bytes: Uint8Array<ArrayBuffer>): Promise<Message | undefined> {
    let chunk;
    try {
      chunk = await this.keys.receive.decrypt(bytes);
    } catch (error) {
      if (error instanceof DOMException && error.name === "OperationError") return;
      throw error;
    }
    if (this.ended) return;
    const id = view(chunk).getUint32(0), index = view(chunk).getUint16(4), last = chunk[6];
    const part = chunk.subarray(7);
    let partial = this.partial.get(id);
    if (!partial && id < this.incoming) return;
    const valid = part.length > 0 && part.length <= chunkSize && (last === 1 || (last === 0 && part.length === chunkSize));
    if (!valid || (partial ? index !== partial.parts.length || partial.size + part.length > maxMessage :
      this.partial.size >= 2 || id !== this.incoming || id === 0xffffffff || index !== 0)) {
      this.drop(id);
      if (id === this.incoming) this.incoming++;
      this.onError("too_large");
      return;
    }
    if (!partial) {
      this.incoming++;
      partial = {parts: [], size: 0, timer: setTimeout(() => {
        this.drop(id);
        this.onError("too_large");
      }, 30000)};
      this.partial.set(id, partial);
    }
    partial.parts.push(part);
    partial.size += part.length;
    if (!last) return;
    this.drop(id);
    try {
      const message = record(json(concat(...partial.parts)));
      requireThat(typeof message.op === "string");
      return message;
    } catch {
      this.onError("invalid");
    }
  }
}

export function version(message: Message) {
  const m = object(message, "op v");
  return m.op === "version" && m.v === 1;
}
