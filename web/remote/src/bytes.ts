export const utf8 = new TextEncoder();
const decoder = new TextDecoder("utf-8", {fatal: true, ignoreBOM: true});
export const text = (bytes: Uint8Array<ArrayBuffer>) => decoder.decode(bytes);
export const equal = (a: Uint8Array<ArrayBuffer>, b: Uint8Array<ArrayBuffer>) => a.length === b.length && a.every((byte, i) => byte === b[i]);
export const random = (size: number) => crypto.getRandomValues(new Uint8Array(size));
export const sha = async (data: Uint8Array<ArrayBuffer>) => new Uint8Array(await crypto.subtle.digest("SHA-256", data));
export const view = (a: Uint8Array<ArrayBuffer>) => new DataView(a.buffer, a.byteOffset, a.byteLength);
export const MAX_U64 = (1n << 64n) - 1n;

export function requireThat(condition: unknown): asserts condition {
  if (!condition) throw Error("Invalid Remote data");
}

export function concat(...parts: Uint8Array<ArrayBuffer>[]) {
  const result = new Uint8Array(parts.reduce((size, part) => size + part.length, 0));
  let offset = 0;
  for (const part of parts) {
    result.set(part, offset);
    offset += part.length;
  }
  return result;
}

export function base64(bytes: Uint8Array<ArrayBuffer>) {
  let binary = "";
  for (let i = 0; i < bytes.length; i += 8192) binary += String.fromCharCode(...bytes.subarray(i, i + 8192));
  return btoa(binary);
}

export const b64 = (bytes: Uint8Array<ArrayBuffer>) => base64(bytes).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");

export function unb64(value: unknown, length?: number) {
  requireThat(typeof value === "string" && /^[A-Za-z0-9_-]+$/.test(value));
  const result = Uint8Array.from(atob(value.replace(/-/g, "+").replace(/_/g, "/")), char => char.charCodeAt(0));
  requireThat(b64(result) === value && (length === undefined || result.length === length));
  return result;
}

export const pack = (value: unknown) => utf8.encode(JSON.stringify(value));
export const display = (value: unknown): value is string => typeof value === "string" &&
  value.length > 0 && utf8.encode(value).length <= 128 && !/[\p{Cc}\uFEFF]/u.test(value);

export function json(bytes: Uint8Array<ArrayBuffer>): unknown {
  const source = text(bytes);
  const object: unknown = JSON.parse(source);
  const keys: Set<string>[] = [];
  for (const token of source.matchAll(/"(?:[^"\\]|\\[\s\S])*"\s*:?|[{}]/g)) {
    if (token[0] === "{") keys.push(new Set());
    else if (token[0] === "}") keys.pop();
    else if (token[0].endsWith(":")) {
      const key: string = JSON.parse(token[0].slice(0, -1));
      const scope = keys.at(-1)!;
      requireThat(!scope.has(key));
      scope.add(key);
    }
  }
  return object;
}

export function record(value: unknown): Record<string, unknown> {
  requireThat(value !== null && typeof value === "object" && !Array.isArray(value));
  return value as Record<string, unknown>;
}

export function object(value: unknown, required: string, optional = "") {
  const fields = record(value);
  const names = required.split(" ").filter(Boolean);
  const allowed = [...names, ...optional.split(" ").filter(Boolean)];
  requireThat(names.every(name => Object.hasOwn(fields, name)) && Object.keys(fields).every(name => allowed.includes(name)));
  return fields;
}
