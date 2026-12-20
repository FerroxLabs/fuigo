import {concat, equal, MAX_U64, requireThat, sha, utf8, view} from "./bytes.js";

const IK = "Noise_IKpsk2_25519_AESGCM_SHA256";
const KK = "Noise_KK_25519_AESGCM_SHA256";
const empty = new Uint8Array();
const prologue = utf8.encode("fuigo-remote/1");
export type OfferSecret = {id: Uint8Array<ArrayBuffer>; psk: Uint8Array<ArrayBuffer>};

export async function deviceKey(): Promise<CryptoKeyPair> {
  return await crypto.subtle.generateKey("X25519", false, ["deriveBits"]) as CryptoKeyPair;
}
export const publicKey = async (key: CryptoKeyPair) => new Uint8Array(await crypto.subtle.exportKey("raw", key.publicKey));

async function dh(pair: CryptoKeyPair, peer: Uint8Array<ArrayBuffer>) {
  const publicPart = await crypto.subtle.importKey("raw", peer, "X25519", false, []);
  const shared = new Uint8Array(await crypto.subtle.deriveBits({name: "X25519", public: publicPart}, pair.privateKey, 256));
  requireThat(shared.some(byte => byte !== 0));
  return shared;
}

async function hkdf(salt: Uint8Array<ArrayBuffer>, input: Uint8Array<ArrayBuffer>, count: number) {
  const key = await crypto.subtle.importKey("raw", input, "HKDF", false, ["deriveBits"]);
  const output = new Uint8Array(await crypto.subtle.deriveBits({name: "HKDF", hash: "SHA-256", salt, info: empty}, key, count * 256));
  return Array.from({length: count}, (_, i) => output.slice(i * 32, (i + 1) * 32));
}

class Cipher {
  private nonce = 0n;
  private constructor(private key: CryptoKey) {}

  static async from(bytes: Uint8Array<ArrayBuffer>) {
    return new Cipher(await crypto.subtle.importKey("raw", bytes, "AES-GCM", false, ["encrypt", "decrypt"]));
  }

  private parameters(additionalData: Uint8Array<ArrayBuffer>) {
    requireThat(this.nonce < MAX_U64);
    const iv = new Uint8Array(12);
    view(iv).setBigUint64(4, this.nonce);
    return {name: "AES-GCM", iv, additionalData};
  }

  async encrypt(plaintext: Uint8Array<ArrayBuffer>, aad = empty) {
    const bytes = await crypto.subtle.encrypt(this.parameters(aad), this.key, plaintext);
    this.nonce++;
    return new Uint8Array(bytes);
  }

  async decrypt(ciphertext: Uint8Array<ArrayBuffer>, aad = empty) {
    const bytes = await crypto.subtle.decrypt(this.parameters(aad), this.key, ciphertext);
    this.nonce++;
    return new Uint8Array(bytes);
  }
}

class Symmetric {
  private cipher?: Cipher;
  constructor(private ck: Uint8Array<ArrayBuffer>, public hash = ck) {}

  async mixHash(data: Uint8Array<ArrayBuffer>) {
    this.hash = await sha(concat(this.hash, data));
  }

  async mixKey(data: Uint8Array<ArrayBuffer>, psk = false) {
    const keys = await hkdf(this.ck, data, psk ? 3 : 2);
    this.ck = keys[0];
    if (psk) await this.mixHash(keys[1]);
    this.cipher = await Cipher.from(keys.at(-1)!);
  }

  async seal(data: Uint8Array<ArrayBuffer>) {
    requireThat(this.cipher);
    const sealed = await this.cipher.encrypt(data, this.hash);
    await this.mixHash(sealed);
    return sealed;
  }

  async open(data: Uint8Array<ArrayBuffer>) {
    requireThat(this.cipher);
    const plaintext = await this.cipher.decrypt(data, this.hash);
    await this.mixHash(data);
    return plaintext;
  }

  async split() {
    const [outbound, inbound] = await hkdf(this.ck, empty, 2);
    const [send, receive] = await Promise.all([Cipher.from(outbound), Cipher.from(inbound)]);
    return {send, receive};
  }
}

export function pairingCode(hash: Uint8Array<ArrayBuffer>) {
  const alphabet = "0123456789ABCDEFGHJKMNPQRSTVWXYZ";
  const bits = view(hash).getUint32(0) >>> 2;
  return Array.from({length: 6}, (_, i) => alphabet[(bits >>> (25 - 5 * i)) & 31]).join("");
}

export async function initiate(pattern: string, local: CryptoKeyPair, peer: Uint8Array<ArrayBuffer>, offer?: OfferSecret) {
  requireThat(pattern === IK || pattern === KK);
  requireThat(peer.length === 32 && (pattern === IK ? offer?.id.length === 16 && offer.psk.length === 32 : !offer));
  return buildHandshake(pattern, local, peer, await deviceKey(), offer);
}

export function pairing(local: CryptoKeyPair, peer: Uint8Array<ArrayBuffer>, offer: OfferSecret) {
  return initiate(IK, local, peer, offer);
}
export function tunnel(local: CryptoKeyPair, peer: Uint8Array<ArrayBuffer>) {
  return initiate(KK, local, peer);
}

async function buildHandshake(pattern: string, local: CryptoKeyPair, peer: Uint8Array<ArrayBuffer>,
                              ephemeral: CryptoKeyPair, offer?: OfferSecret) {
  const name = utf8.encode(pattern);
  const state = new Symmetric(name.length <= 32 ? concat(name, new Uint8Array(32 - name.length)) : await sha(name));
  const localPublic = await publicKey(local);
  await state.mixHash(offer ? concat(prologue, offer.id) : prologue);
  if (!offer) await state.mixHash(localPublic);
  await state.mixHash(peer);

  const ephemeralPublic = await publicKey(ephemeral);
  await state.mixHash(ephemeralPublic);
  if (offer) await state.mixKey(ephemeralPublic);
  await state.mixKey(await dh(ephemeral, peer));
  const encryptedStatic = offer ? await state.seal(localPublic) : empty;
  await state.mixKey(await dh(local, peer));
  const message = concat(ephemeralPublic, encryptedStatic, await state.seal(empty));

  let complete = false;
  return {
    message,
    async finish(response: Uint8Array<ArrayBuffer>) {
      requireThat(!complete && response.length === 48);
      complete = true;
      const responder = response.subarray(0, 32);
      await state.mixHash(responder);
      if (offer) await state.mixKey(responder);
      await state.mixKey(await dh(ephemeral, responder));
      await state.mixKey(await dh(local, responder));
      if (offer) await state.mixKey(offer.psk, true);
      requireThat(equal(await state.open(response.subarray(32)), empty));
      return {...await state.split(), hash: state.hash, code: offer ? pairingCode(state.hash) : undefined};
    }
  };
}

export type Handshake = Awaited<ReturnType<typeof initiate>>;
export type Ciphers = Awaited<ReturnType<Handshake["finish"]>>;
