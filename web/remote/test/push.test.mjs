import assert from "node:assert/strict";
import {test} from "node:test";
import {pathToFileURL} from "node:url";

// The page's push record when the computer retired it (W-REMOTE 3.5: a new login on the computer retires that
// login's registrations and requires a fresh opt-in and subscription).
const root = pathToFileURL(process.env.REMOTE_TEST_SITE + "/");
const pins = await import(new URL("config.js", root));
const records = new Map();
let held = Promise.resolve();
Object.defineProperty(globalThis, "location", {value: {origin: pins.pageOrigin}});
Object.defineProperty(navigator, "locks", {value: {request: (_, task) => {
  const result = held.then(task);
  held = result.catch(() => undefined);
  return result;
}}});
globalThis.indexedDB = {
  open() {
    const request = {};
    queueMicrotask(() => {
      request.result = {transaction() {
        const finish = result => { queueMicrotask(() => tx.oncomplete()); return {result}; };
        const tx = {objectStore: () => ({
          get: key => finish(structuredClone(records.get(key))),
          put: (value, key) => { records.set(key, structuredClone(value)); return finish(key); },
          delete: key => { records.delete(key); return finish(undefined); }
        })};
        return tx;
      }};
      request.onsuccess();
    });
    return request;
  }
};
let current, made = 0;
function subscription() {
  const n = ++made;
  return {
    endpoint: "https://fcm.googleapis.com/fcm/send/" + n, unsubscribed: false,
    getKey: name => new Uint8Array(name === "p256dh" ? 65 : 16).fill(n).buffer,
    async unsubscribe() { this.unsubscribed = true; if (current === this) current = undefined; return true; }
  };
}
const registration = {
  pushManager: {async getSubscription() { return current ?? null; }, async subscribe() { return current = subscription(); }},
  async getNotifications() { return []; }
};
Object.defineProperty(navigator, "serviceWorker", {value: {ready: Promise.resolve(registration), async getRegistration() { return registration; }}});
Object.assign(globalThis, {BroadcastChannel: class extends EventTarget { postMessage() {} }, window: globalThis, PushManager: class {}, Notification: {requestPermission: async () => "granted"},
  matchMedia: () => ({matches: true})});

const machine = "AAAAAAAAAAAAAAAAAAAAAA";
const host = {endpoint: new Uint8Array(8).fill(1), machine, label: "Desk"};
records.set("login", {sub: "00000000-0000-4000-8000-000000000001", session: "00000000-0000-4000-8000-000000000003", generation: 1});

test("a registration the computer retired shows push off, and Enable makes a fresh opt-in", async () => {
  const push = await import(new URL("push.js", root));
  const sent = [];
  const link = {active: () => [host], send: async (_, message) => { sent.push(message); return true; }};
  await push.enablePush(1);
  const old = await push.pushRecord();
  await push.registerPush(link, host);
  await push.pushAck(host, old.registration_id);
  const first = current;
  assert.equal(typeof push.pushRetired, "function", "the page has no way to learn its registration was retired");
  assert.equal(await push.pushRetired(link, {...host, machine: "BBBBBBBBBBBBBBBBBBBBBB"}, old.registration_id), false,
    "a machine this registration never reached");
  assert.equal(await push.pushRetired(link, host, Buffer.alloc(16, 9).toString("base64url")), false, "another id");
  assert.ok(await push.pushRecord());
  assert.equal(await push.pushRetired(link, host, old.registration_id), true);
  assert.equal(await push.pushRecord(), undefined, "push shows off");
  assert.equal(first.unsubscribed, true, "the old subscription is unsubscribed");
  assert.equal(records.has("push-cleanup"), false);
  assert.deepEqual(sent.at(-1), {op: "push_unregister", registration_id: old.registration_id});
  assert.equal(await push.pushRetired(link, host, old.registration_id), false, "the ack of the page's own unregister");
  sent.length = 0;
  await push.enablePush(1);
  const fresh = await push.pushRecord();
  assert.notEqual(fresh.registration_id, old.registration_id);
  assert.notEqual(fresh.body.vapid_private, old.body.vapid_private);
  assert.notEqual(fresh.body.endpoint, old.body.endpoint);
  assert.deepEqual(fresh.machines, []);
  await push.registerPush(link, host);
  assert.deepEqual(sent.map(message => [message.op, message.registration_id]), [["push_register", fresh.registration_id]]);
});
