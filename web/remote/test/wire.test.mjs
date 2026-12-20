import assert from "node:assert/strict";
import {after, before, test} from "node:test";
import {readFileSync} from "node:fs";
import {pathToFileURL} from "node:url";
import {encOffer, endpoint, f, header, id, pkcs8, raw, responder, sessionHash, u64, wrapped} from "./vectors.mjs";

const root = pathToFileURL(process.env.REMOTE_TEST_SITE + "/");
const {b64, equal, json, unb64} = await import(new URL("bytes.js", root));
const {Transport, offer, phoneFrame, splitFrame, frame, zero, lease, hosts} = await import(new URL("wire.js", root));
const {pairing, tunnel, initiate, deviceKey} = await import(new URL("noise.js", root));
const {deepLink} = await import(new URL("deep-link.js", root));
const {relayURL, pageOrigin} = await import(new URL("config.js", root));
const same = (left, right) => assert.ok(equal(left, right), "byte mismatch");
const then = 1800000000000;
const e = endpoint("host-e"), p = endpoint("phone-e");
let ephemeral;
const original = crypto.subtle.generateKey;
async function key(name) {
  return {
    privateKey: await crypto.subtle.importKey("pkcs8", pkcs8(f(name)), "X25519", false, ["deriveBits"]),
    publicKey: await crypto.subtle.importKey("raw", raw(name), "X25519", true, [])
  };
}
before(() => { crypto.subtle.generateKey = async (...args) => ephemeral ? key(ephemeral) : original.call(crypto.subtle, ...args); });
after(() => { crypto.subtle.generateKey = original; });
const bytes = string => Buffer.from(string, "base64url");
const snow = process.env.REMOTE_SNOW_VECTOR_FILE && JSON.parse(readFileSync(process.env.REMOTE_SNOW_VECTOR_FILE, "utf8"));

test("vector 1: offer offsets, expiry and admission encodings", () => {
  const wireRelay = "wss://remote.murage.ai/v1/remote/ws";
  const binary = encOffer(wireRelay);
  const link = pageOrigin + "/#pair=" + b64(binary);
  const o = offer(link, pageOrigin, wireRelay, then);
  assert.equal(binary[0], 1);
  same(binary.subarray(1,17), o.id);
  same(binary.subarray(17,49), o.psk);
  same(binary.subarray(49,57), u64(o.expiry));
  same(binary.subarray(57,89), o.key);
  same(binary.subarray(89,97), o.endpoint);
  assert.equal(binary.readUInt16BE(97), wireRelay.length);
  assert.equal(o.name, "Desk");
  assert.throws(() => offer(link, pageOrigin, wireRelay, then + 120000));
  assert.throws(() => offer(link + "=", pageOrigin, wireRelay, then));
  for (const bad of [relayURL.replace("wss:", "ws:"), relayURL + "?a=1", relayURL + "/", relayURL.replace("/v1", ":444/v1"),
    relayURL.replace("//", "//user@"), relayURL.replace("/v1", ".example/v1"), "wss://127.0.0.1/v1/remote/ws"]) {
    assert.throws(() => offer(pageOrigin + "/#pair=" + b64(encOffer(bad)), pageOrigin, relayURL, then));
  }
  const hostState = header(1, zero, e, Buffer.concat([u64(7), Buffer.of(0, 1), sessionHash("block")]));
  assert.equal(hostState.length, 59);
  const timed = header(7, zero, e, Buffer.concat([u64(then), u64(then + 90000), u64(then + 60000)]));
  assert.equal(timed.length, 41);
  assert.deepEqual(lease(phoneFrame(timed).payload, then / 1000 + 100), {checked: BigInt(then), deadline: BigInt(then+90000), renew: BigInt(then+60000)});
  assert.throws(() => phoneFrame(hostState, p));
  if (snow) { same(bytes(snow.offer), binary); same(bytes(snow.state), hostState); same(bytes(snow.lease), timed); }
});

test("vector 2: IK proof, headers, code and wrong psk", async () => {
  const phone = await key("phone");
  ephemeral = "ik-p";
  const secrets = {id: id("offer"), psk: f("psk")};
  const initiator = await pairing(phone, raw("host"), secrets);
  const ik1 = frame(10, e, Buffer.concat([secrets.id, initiator.message]));
  assert.equal(ik1.length, 129);
  const host = responder(true, raw("phone"), initiator.message);
  const ik2 = header(11, e, p, Buffer.concat([secrets.id, host.reply]));
  assert.equal(ik2.length, 81);
  const keys = await initiator.finish(phoneFrame(ik2, p).payload.subarray(16));
  same(keys.hash, host.hash);
  assert.ok(keys.code === Array.from({length: 6}, (_, i) => {
    const bits = Array.from({length: 5}, (_, j) => (host.hash[(i*5+j) >> 3] >> (7-(i*5+j)%8)) & 1);
    return "0123456789ABCDEFGHJKMNPQRSTVWXYZ"[parseInt(bits.join(""), 2)];
  }).join(""), "pairing code mismatch");
  const hello = wrapped({op: "hello", device_name: "Phone"});
  const encrypted = await keys.send.encrypt(hello);
  same(host.open(encrypted, 0), hello);
  const paired = host.seal(wrapped({op: "paired"}), 0);
  same(await keys.receive.decrypt(paired), wrapped({op: "paired"}));
  const wrong = await pairing(phone, raw("host"), {...secrets, psk: f("wrong")});
  await assert.rejects(wrong.finish(responder(true, raw("phone"), wrong.message).reply));
  if (snow) {
    for (const [field, value] of Object.entries({ik1, ik2, ikHash: keys.hash, hello: encrypted, paired, device: host.device})) same(bytes(snow[field]), value);
  }
  ephemeral = undefined;
  assert.equal((await deviceKey()).privateKey.extractable, false);
  await assert.rejects(initiate("Noise_NN_25519_AESGCM_SHA256", phone, raw("host")));
});

test("vector 3: KK, fragmentation, corruption, replay and fresh retry", async () => {
  const phone = await key("phone");
  const msg = {op:"prompt", session:"s", text:"", client_msg_id:b64(id("msg"))};
  msg.text = "x".repeat(61441 - Buffer.byteLength(JSON.stringify(msg)));
  for (const retry of [false, true]) {
    const local = retry ? endpoint("retry-e") : p;
    ephemeral = retry ? "retry-p" : "kk-p";
    const start = await tunnel(phone, raw("host"));
    const host = responder(false, raw("phone"), start.message, undefined, retry ? "retry-h" : "kk-h");
    const kk1 = frame(13, e, Buffer.concat([host.device, start.message]));
    const forwarded = header(13, local, e, Buffer.concat([host.device, sessionHash("session"), start.message]));
    const kk2 = header(14, e, local, host.reply);
    assert.deepEqual([kk1.length, forwarded.length, kk2.length], [81, 113, 65]);
    const keys = await start.finish(host.reply);
    same(keys.hash, host.hash);
    const sent = [], errors = [];
    const transport = new Transport(keys, async data => sent.push(data), code => errors.push(code));
    const version = {op:"version", v:1};
    await transport.send(version);
    same(host.open(sent[0], 0), wrapped(version));
    const hostVersion = host.seal(wrapped(version), 0);
    assert.deepEqual(await transport.receive(hostVersion), version);
    await transport.send(msg);
    assert.deepEqual(sent.slice(1).map(chunk => frame(15, e, chunk).length), [61480, 41]);
    let incomingNonce = 1;
    const hostReceive = packet => {
      try {
        const clear = host.open(packet, incomingNonce);
        incomingNonce++;
        return clear;
      } catch { return undefined; }
    };
    const badChunk = Uint8Array.from(sent[1]);
    badChunk[badChunk.length - 1] ^= 1;
    assert.equal(hostReceive(badChunk), undefined);
    const first = hostReceive(sent[1]);
    same(first, wrapped(null, 1, 0, false, Buffer.from(JSON.stringify(msg)).subarray(0, 61440)));
    assert.equal(hostReceive(sent[1]), undefined);
    const last = hostReceive(sent[2]);
    same(last, wrapped(null, 1, 1, true, Buffer.from(JSON.stringify(msg)).subarray(61440)));
    assert.ok(Buffer.concat([first.subarray(7), last.subarray(7)]).equals(Buffer.from(JSON.stringify(msg))));
    if (!retry) {
      const lost = phoneFrame(header(9, zero, p, e), p);
      same(lost.payload, e);
      assert.throws(() => phoneFrame(header(14, e, p, host.reply), endpoint("retry-e")));
    }
    const ack = {op:"ack", client_msg_id:msg.client_msg_id};
    const intact = host.seal(wrapped(ack, 1), 1);
    const damaged = Uint8Array.from(intact);
    damaged[damaged.length - 1] ^= 1;
    assert.equal(await transport.receive(damaged), undefined);
    assert.deepEqual(await transport.receive(intact), ack);
    assert.equal(await transport.receive(intact), undefined);
    assert.deepEqual(errors, []);
    if (!retry && snow) for (const [field, value] of Object.entries({kk1, forwarded, kk2, v: sent[0], hostVersion, chunk1: sent[1], chunk2: sent[2], ack: intact})) same(bytes(snow[field]), value);
    if (retry && snow) for (const [field, value] of Object.entries({retry1:kk1, retryForwarded:forwarded, retry2:kk2})) same(bytes(snow[field]), value);
    transport.close();
  }
  ephemeral = undefined;
});

test("relay phone ingress checks direction, kind, sizes, sorting and assigned endpoint", () => {
  for (const kind of [0, 1, 2, 3, 4, 5, 8, 10, 13, 17]) {
    assert.throws(() => phoneFrame(header(kind, zero, p, Buffer.alloc(16)), p));
  }
  assert.throws(() => phoneFrame(header(16, zero, p, Buffer.alloc(0)), p));
  assert.throws(() => phoneFrame(header(9, zero, p, zero), p));
  assert.throws(() => phoneFrame(header(14, e, e, Buffer.alloc(48)), p));
  assert.throws(() => splitFrame(header(15, e, p, Buffer.alloc(61464))));
  assert.throws(() => splitFrame(header(15, e, p, Buffer.alloc(23))));
  assert.deepEqual(hosts(Buffer.of(0)), []);
  assert.throws(() => hosts(Buffer.of(0,0)));
  assert.throws(() => hosts(Buffer.of(65)));
  assert.throws(() => hosts(Buffer.concat([Buffer.of(1), zero, id("offer"), Buffer.of(1,65)])));
});

test("deep links stay at the page origin and reject extra, duplicate or noncanonical fields", () => {
  const machine = b64(id("offer"));
  assert.equal(deepLink("/#m=" + machine + "&s=a%20b%2F%E2%98%83").url,
    pageOrigin + "/#m=" + machine + "&s=a%20b%2F%E2%98%83");
  for (const bad of ["//evil/", "https://evil/#m=", "/#m=" + machine + "&s=%61", "/#m=" + machine + "&s=a&x=b",
    "/#m=" + machine + "&s=", "/#m=" + machine + "&m=" + machine + "&s=a"]) assert.throws(() => deepLink(bad));
  assert.throws(() => unb64("AB"));
  assert.throws(() => json(Buffer.from('{"op":"a","\\u006fp":"b"}')));
});
