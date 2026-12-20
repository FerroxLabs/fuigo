'use strict';

const {createHash, createHmac, createCipheriv, createPrivateKey, createPublicKey, diffieHellman} = require('node:crypto');
const concat = (...parts) => Buffer.concat(parts);
const hash = data => createHash('sha256').update(data).digest();
const hmac = (key, data) => createHmac('sha256', key).update(data).digest();
const F = label => hash(Buffer.from('fuigo-remote/1/test/' + label));
const bytes = (...values) => Buffer.from(values);
const uint = (value, size) => {
    const out = Buffer.alloc(size);
    if (size === 8) out.writeBigUInt64BE(BigInt(value));
    else out.writeUIntBE(value, 0, size);
    return out;
};
const key = (label) => {
    const privateKey = createPrivateKey({
        key: concat(Buffer.from('302e020100300506032b656e04220420', 'hex'), F(label)),
        type: 'pkcs8',
        format: 'der',
    });
    const pubKey = createPublicKey(privateKey);
    return {privateKey, pubKey, bytes: pubKey.export({type: 'spki', format: 'der'}).subarray(-32)};
};
const dh = (left, right) => {
    const a = diffieHellman({privateKey: left.privateKey, publicKey: right.pubKey});
    const b = diffieHellman({privateKey: right.privateKey, publicKey: left.pubKey});
    if (!a.equals(b)) throw new Error('test DH mismatch');
    return a;
};
const hkdf = (key, input, length) => {
    const temp = hmac(key, input);
    let previous = Buffer.alloc(0);
    return Array.from({length}, (_, index) => {
        previous = hmac(temp, concat(previous, bytes(index + 1)));
        return previous;
    });
};
const encrypt = (key, nonce, aad, plain) => {
    const cipher = createCipheriv('aes-256-gcm', key, concat(Buffer.alloc(4), uint(nonce, 8)));
    cipher.setAAD(aad);
    return concat(cipher.update(plain), cipher.final(), cipher.getAuthTag());
};
const prologue = Buffer.from('fuigo-remote/1');
const host = key('host'), phone = key('phone');
const offerId = F('offer').subarray(0, 16);
const psk = F('psk');
const hostEndpoint = F('host-e').subarray(0, 8), phoneEndpoint = F('phone-e').subarray(0, 8);
const relay = Buffer.from('wss://remote.murage.ai/v1/remote/ws');
const offer = concat(bytes(1), offerId, psk, uint(1800000120, 8), host.bytes, hostEndpoint,
    uint(relay.length, 2), relay, bytes(4), Buffer.from('Desk'));

function exchange(pairing, p, h) {
    const name = Buffer.from(pairing ? 'Noise_IKpsk2_25519_AESGCM_SHA256' : 'Noise_KK_25519_AESGCM_SHA256');
    let hh = name.length <= 32 ? concat(name, Buffer.alloc(32 - name.length)) : hash(name);
    let ck = hh;
    let k;
    let nonce;
    const mixHash = input => { hh = hash(concat(hh, input)); };
    const mixKey = input => {
        [ck, k] = hkdf(ck, input, 2);
        nonce = 0;
    };
    const mixE = ephemeral => {
        mixHash(ephemeral.bytes);
        if (pairing) mixKey(ephemeral.bytes);
        return ephemeral.bytes;
    };
    const crypt = plain => {
        const ciphertext = encrypt(k, nonce++, hh, plain);
        mixHash(ciphertext);
        return ciphertext;
    };
    const empty = Buffer.alloc(0);
    mixHash(pairing ? concat(prologue, offerId) : prologue);
    if (!pairing) mixHash(phone.bytes);
    mixHash(host.bytes);
    const m1e = mixE(p);
    mixKey(dh(p, host));
    const s = pairing ? crypt(phone.bytes) : empty;
    mixKey(dh(phone, host));
    const m1 = concat(m1e, s, crypt(empty));
    const m2e = mixE(h);
    mixKey(dh(p, h));
    mixKey(dh(phone, h));
    if (pairing) {
        const [chain, tempHash, tempKey] = hkdf(ck, psk, 3);
        ck = chain;
        mixHash(tempHash);
        k = tempKey;
        nonce = 0;
    }
    const m2 = concat(m2e, crypt(empty));
    return {m1, m2, hh, split: hkdf(ck, empty, 2)};
}

const packet = (id, index, last, text) => concat(uint(id, 4), uint(index, 2), bytes(last), Buffer.from(text));
const ik = exchange(true, key('ik-p'), key('ik-h'));
const number = ik.hh.readUInt32BE() >>> 2;
const alphabet = '0123456789ABCDEFGHJKMNPQRSTVWXYZ';
const code = Buffer.from(Array.from({length: 6}, (_, i) => alphabet[(number >>> (25 - 5 * i)) & 31]).join(''));
const hello = encrypt(ik.split[0], 0, Buffer.alloc(0), packet(0, 0, 1, '{"op":"hello","device_name":"Phone"}'));
const paired = encrypt(ik.split[1], 0, Buffer.alloc(0), packet(0, 0, 1, '{"op":"paired"}'));
const kk = exchange(false, key('kk-p'), key('kk-h'));
const version = packet(0, 0, 1, '{"op":"version","v":1}');
const id = F('msg').subarray(0, 16).toString('base64url');
const blank = JSON.stringify({op:'prompt', session:'s', text:'', client_msg_id:id});
const prompt = Buffer.from(JSON.stringify({op:'prompt', session:'s', text:'x'.repeat(61441 - blank.length), client_msg_id:id}));
const chunk0 = encrypt(kk.split[0], 1, Buffer.alloc(0), packet(1, 0, 0, prompt.subarray(0, 61440)));
const chunk1 = encrypt(kk.split[0], 2, Buffer.alloc(0), packet(1, 1, 1, prompt.subarray(61440)));

// Only aggregate vectors leave the process. A failure never emits a key, code, payload or offer.
const vectors = {
    offer: hash(offer),
    ik: hash(concat(ik.m1, ik.m2, ik.hh, code, hello, paired)),
    kk: hash(concat(kk.m1, kk.m2, encrypt(kk.split[0], 0, Buffer.alloc(0), version),
        encrypt(kk.split[1], 0, Buffer.alloc(0), version), chunk0, chunk1)),
};
if (hostEndpoint.length !== 8 || phoneEndpoint.length !== 8) throw new Error('bad endpoint width');
console.log(JSON.stringify(Object.fromEntries(Object.entries(vectors).map(([name, value]) => [name, value.toString('hex')]))));
