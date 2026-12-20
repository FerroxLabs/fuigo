import {createCipheriv, createDecipheriv, createHash, createHmac, createPrivateKey, createPublicKey, diffieHellman} from "node:crypto";

const cat = (...parts) => Buffer.concat(parts);
const cipherName = "aes-256-gcm";
const digest = data => createHash("sha256").update(data).digest();
export const f = name => digest("fuigo-remote/1/test/" + name);
export const pkcs8 = bytes => cat(Buffer.from("302e020100300506032b656e04220420", "hex"), bytes);
const priv = name => createPrivateKey({key: pkcs8(f(name)), type: "pkcs8", format: "der"});
const pub = bytes => createPublicKey({key: cat(Buffer.from("302a300506032b656e032100", "hex"), bytes), type: "spki", format: "der"});
export const raw = name => createPublicKey(priv(name)).export({type: "spki", format: "der"}).subarray(-32);
export const endpoint = name => f(name).subarray(0, 8);
export const id = name => f(name).subarray(0, 16);
export const u64 = n => {const bytes = Buffer.alloc(8); bytes.writeBigUInt64BE(BigInt(n)); return bytes;};
export const sessionHash = name => {
  const bytes = id(name);
  bytes[6] = 0x40 | (bytes[6] & 15);
  bytes[8] = 0x80 | (bytes[8] & 63);
  const hex = bytes.toString("hex");
  return digest(hex.replace(/^(.{8})(.{4})(.{4})(.{4})/, "$1-$2-$3-$4-"));
};
export const header = (kind, from, to, payload) => cat(Buffer.of(kind), from, to, payload);
export const encOffer = relay => {
  const length = Buffer.alloc(2);
  length.writeUInt16BE(relay.length);
  return cat(Buffer.of(1), id("offer"), f("psk"), u64(1800000120), raw("host"), endpoint("host-e"),
    length, Buffer.from(relay), Buffer.from([4]), Buffer.from("Desk"));
};

function hmac(key, data) { return createHmac("sha256", key).update(data).digest(); }
function hkdf(chaining, data, count) {
  const prk = hmac(chaining, data);
  let prev = Buffer.alloc(0);
  return Array.from({length: count}, (_, i) => prev = hmac(prk, cat(prev, Buffer.of(i + 1))));
}
function encrypt(key, index, input, aad = Buffer.alloc(0)) {
  const cipher = createCipheriv(cipherName, key, cat(Buffer.alloc(4), u64(index)));
  cipher.setAAD(aad);
  return cat(cipher.update(input), cipher.final(), cipher.getAuthTag());
}
function decrypt(key, index, input, aad) {
  const cipher = createDecipheriv(cipherName, key, cat(Buffer.alloc(4), u64(index)));
  cipher.setAAD(aad);
  cipher.setAuthTag(input.subarray(-16));
  return cat(cipher.update(input.subarray(0, -16)), cipher.final());
}

// Independent responder used by both the loopback fixture and the vector tests.
export function responder(ik, phonePublic, message, psk = f("psk"), ephemeral = ik ? "ik-h" : "kk-h") {
  const pattern = Buffer.from(ik ? "Noise_IKpsk2_25519_AESGCM_SHA256" : "Noise_KK_25519_AESGCM_SHA256");
  let hash = Buffer.alloc(32);
  pattern.copy(hash);
  let chaining = hash, key, nonce = 0;
  const mix = data => { hash = digest(cat(hash, data)); };
  const keyMix = data => { [chaining, key] = hkdf(chaining, data, 2); nonce = 0; };
  const dh = (local, remote) => keyMix(diffieHellman({privateKey: priv(local), publicKey: pub(remote)}));
  const open = bytes => { const data = decrypt(key, nonce++, bytes, hash); mix(bytes); return data; };
  const seal = data => { const bytes = encrypt(key, nonce++, data, hash); mix(bytes); return bytes; };
  mix(cat(Buffer.from("fuigo-remote/1"), ik ? id("offer") : Buffer.alloc(0)));
  if (!ik) mix(phonePublic);
  mix(raw("host"));
  const peer = message.subarray(0, 32);
  mix(peer);
  if (ik) keyMix(peer);
  dh("host", peer);
  const phone = ik ? open(message.subarray(32, 80)) : phonePublic;
  dh("host", phone);
  open(message.subarray(-16));
  const e = raw(ephemeral);
  mix(e);
  if (ik) keyMix(e);
  dh(ephemeral, peer);
  dh(ephemeral, phone);
  if (ik) {
    const [ck, temp, k] = hkdf(chaining, psk, 3);
    chaining = ck; mix(temp); key = k; nonce = 0;
  }
  const reply = cat(e, seal(Buffer.alloc(0)));
  const [p, h] = hkdf(chaining, Buffer.alloc(0), 2);
  return {reply, hash, phone, device: digest(phone).subarray(0, 16),
    open: (bytes, i) => decrypt(p, i, bytes, Buffer.alloc(0)),
    seal: (bytes, i) => encrypt(h, i, bytes)};
}

export function wrapped(message, id = 0, index = 0, last = true, serialized) {
  const prefix = Buffer.alloc(7);
  prefix.writeUInt32BE(id);
  prefix.writeUInt16BE(index, 4);
  prefix[6] = Number(last);
  return cat(prefix, serialized ?? Buffer.from(JSON.stringify(message)));
}
