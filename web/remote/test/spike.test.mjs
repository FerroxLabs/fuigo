import assert from "node:assert/strict";
import {readFileSync} from "node:fs";
import {runInNewContext} from "node:vm";
import {setTimeout as wait} from "node:timers/promises";
import {test} from "node:test";

const html = readFileSync(new URL("../spike/index.html", import.meta.url), "utf8");
const script = html.match(/<script>([\s\S]+)<\/script>/)[1];

test("spike reports local observations and asks the browser for push only on tap", async () => {
  const elements = new Map(Array.from(html.matchAll(/id="([^"]+)"[^>]*>([^<]*)/g), match => [
    match[1], {textContent:match[2], paused:false, async play() {}}
  ]));
  let prompt = 0, subscriptions = 0, retired = 0, stopped = 0, marker;
  const registration = {pushManager:{
    async getSubscription() { return null; },
    async subscribe({userVisibleOnly, applicationServerKey}) {
      assert.equal(userVisibleOnly, true);
      assert.equal(applicationServerKey.length, 65);
      subscriptions++;
      return {async unsubscribe() { retired++; return true; }};
    }
  }};
  const scope = {
    Date, crypto, Uint8Array, setTimeout, document:{getElementById:id => elements.get(id)},
    matchMedia: () => ({matches:true}),
    Notification:{async requestPermission() { prompt++; return "granted"; }},
    navigator:{
      serviceWorker:{async register() {},ready:Promise.resolve(registration)},
      mediaDevices:{async getUserMedia() { return {getTracks:() => [{stop() { stopped++; }}]}; }}
    },
    BarcodeDetector:class {async detect() { return [{rawValue:"private-qr-content"}]; }},
    indexedDB:{open() {
      const request = {};
      queueMicrotask(() => {
        request.result = {close() {}, transaction() {
          const transaction = {objectStore:() => ({
            put(value) { marker = value; queueMicrotask(() => transaction.oncomplete()); return {}; },
            get() { queueMicrotask(() => transaction.oncomplete()); return {result:marker}; }
          })};
          return transaction;
        }};
        request.onsuccess();
      });
      return request;
    }},
    fetch() { assert.fail("spike initiated a request"); }
  };
  runInNewContext(script, scope);
  for (let i=0;i<100 && elements.get("x25519").textContent.includes("pending");i++) await wait(10);
  assert.match(elements.get("x25519").textContent, /PASS$/);
  assert.equal(prompt + subscriptions, 0);
  await elements.get("push-button").onclick();
  assert.deepEqual([prompt,subscriptions,retired], [1,1,1]);
  assert.match(elements.get("permission").textContent, /PASS$/);
  assert.match(elements.get("subscription").textContent, /PASS$/);
  await elements.get("camera-button").onclick();
  assert.match(elements.get("camera").textContent, /PASS$/);
  assert.match(elements.get("qr").textContent, /PASS$/);
  assert.equal(stopped, 1);
  await elements.get("mail-start").onclick();
  await elements.get("mail-return").onclick();
  assert.match(elements.get("db").textContent, /PASS$/);
  assert.ok([...elements.values()].every(el => !el.textContent.includes("private-qr-content")));
});
