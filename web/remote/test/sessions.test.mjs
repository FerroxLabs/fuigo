import assert from "node:assert/strict";
import {test} from "node:test";
import {pathToFileURL} from "node:url";

const root = pathToFileURL(process.env.REMOTE_TEST_SITE + "/");
class Element {
  children = [];
  hidden = false;
  textContent = "";
  dataset = {};
  value = "";
  files = [];
  append(...nodes) { this.children.push(...nodes); }
  replaceChildren(...nodes) { this.children = nodes; }
  prepend(...nodes) { this.children.unshift(...nodes); }
  remove() { this.gone = true; }
  reset() {}
  querySelectorAll() { return []; }
  get childElementCount() { return this.children.length; }
}
const elements = new Map();
globalThis.document = {getElementById: id => elements.get(id) ?? elements.set(id, new Element()).get(id), createElement: () => new Element()};
const storage = new Map();
globalThis.sessionStorage = {getItem: key => storage.get(key) ?? null, setItem: (key, value) => storage.set(key, value), removeItem: key => storage.delete(key)};
globalThis.BroadcastChannel = class extends EventTarget { postMessage() {} };
globalThis.confirm = () => true;
const clock = Date.now;
let elapsed = 0;
Date.now = () => clock() + elapsed;
const {Sessions} = await import(new URL("session.js", root));
const {b64} = await import(new URL("bytes.js", root));
const el = id => document.getElementById(id);
const host = number => ({endpoint: new Uint8Array(8).fill(number), machine: "AAAAAAAAAAAAAAAAAAAAAA", label: "Desk"});
const rows = [{session:"s", repo:"repo", title:"Work", activity:"Idle", connected:true, owner:true}];
const settle = () => new Promise(resolve => setTimeout(resolve, 20));
const prompts = sent => sent.filter(([, message]) => message.op === "prompt");
const lines = () => el("undelivered").children.filter(line => !line.gone);

async function typed(sessions, sent, text) {
  sessions.receive(host(1), {op:"rows", rows});
  el("rows").children.find(child => child.onclick).onclick();
  el("prompt").value = text;
  await el("composer").onsubmit({preventDefault() {}});
  await settle();
  return prompts(sent).at(-1)[1].client_msg_id;
}

test("a prompt older than two minutes is not sent again by itself and offers Send again", async () => {
  const sent = [];
  let accept = false;
  const sessions = new Sessions(async (to, message) => { sent.push([b64(to.endpoint), message]); return accept; }, () => {});
  sessions.restore("sub");
  const id = await typed(sessions, sent, "hello");
  accept = true;
  // A young prompt is resent with the same id when its computer shows the session on a new endpoint.
  sessions.loss(host(1));
  elapsed += 30000;
  sessions.receive(host(2), {op:"rows", rows});
  await settle();
  assert.deepEqual(prompts(sent).map(([to, message]) => [to, message.client_msg_id]), [[b64(host(1).endpoint), id], [b64(host(2).endpoint), id]]);
  // An old one is shown as not delivered and waits for a tap.
  sessions.loss(host(2));
  elapsed += 150000;
  sessions.receive(host(3), {op:"rows", rows});
  await settle();
  assert.equal(prompts(sent).length, 2, "no automatic resend");
  assert.match(lines().at(-1).textContent, /not delivered/i);
  // The line stays until the peer accepted the send.
  accept = false;
  lines().at(-1).children.find(child => child.onclick).onclick();
  await settle();
  assert.equal(lines().length, 1, "refused send keeps the line");
  accept = true;
  lines().at(-1).children.find(child => child.onclick).onclick();
  await settle();
  assert.equal(lines().length, 0);
  const last = prompts(sent).at(-1);
  assert.deepEqual([last[0], last[1].client_msg_id], [b64(host(3).endpoint), id]);
  sessions.receive(host(3), {op:"ack", client_msg_id:id});
  assert.equal(storage.get("fuigo-remote-prompts"), "[]", "removed on ack");
  sessions.clear();
});

test("an unacknowledged prompt whose session or computer is gone is shown as not delivered, never dropped", async () => {
  elapsed = 0;
  const sent = [];
  const sessions = new Sessions(async (to, message) => { sent.push([b64(to.endpoint), message]); return true; }, () => {});
  sessions.restore("sub");
  await typed(sessions, sent, "gone session");
  sessions.receive(host(1), {op:"rows", rows:[]});
  assert.equal(lines().length, 1, "session no longer listed");
  sessions.clear();
  await typed(sessions, sent, "gone computer");
  sessions.loss(host(1));
  elapsed += 130000;
  sessions.sweep();
  assert.equal(lines().length, 1, "computer gone for two minutes");
  sessions.clear();
  // A late answer from the computer takes the line away again.
  for (const answer of [{op:"ack"}, {op:"err", code:"denied"}]) {
    elapsed = 0;
    const id = await typed(sessions, sent, "slow answer");
    elapsed += 130000;
    sessions.sweep();
    assert.equal(lines().length, 1, "no answer for two minutes");
    sessions.receive(host(1), {...answer, client_msg_id:id});
    assert.equal(lines().length, 0, "late " + answer.op);
    sessions.clear();
  }
});

test("unacknowledged prompts survive a reload in this tab as not delivered, are never sent by themselves, and go on sign-out", async () => {
  elapsed = 0;
  storage.clear();
  const sent = [];
  const make = () => new Sessions(async (to, message) => { sent.push([b64(to.endpoint), message]); return true; }, () => {});
  const first = make();
  first.restore("sub");
  const id = await typed(first, sent, "before the reload");
  assert.equal(prompts(sent).length, 1);
  // Reload: the page is empty, the tab's storage is not.
  el("undelivered").replaceChildren();
  const other = make();
  other.restore("other");
  assert.equal(lines().length, 0, "another account sees nothing");
  storage.clear();
  const again = make();
  again.restore("sub");
  await typed(again, sent, "before the reload");
  el("undelivered").replaceChildren();
  const reloaded = make();
  reloaded.restore("sub");
  assert.match(lines().at(-1).textContent, /before the reload/);
  reloaded.receive(host(1), {op:"rows", rows});
  await settle();
  assert.equal(prompts(sent).length, 2, "never sent by itself after the reload");
  assert.ok(id);
  reloaded.forget();
  assert.equal(storage.has("fuigo-remote-prompts"), false, "removed on sign-out");
});

test("a prompt restored after a reload takes its line away on its own machine's ack or error, never on another machine's", async () => {
  for (const answer of [{op:"ack"}, {op:"err", code:"denied"}]) {
    elapsed = 0;
    storage.clear();
    el("undelivered").replaceChildren();
    const sent = [];
    const make = () => new Sessions(async (to, message) => { sent.push([b64(to.endpoint), message]); return true; }, () => {});
    const first = make();
    first.restore("sub");
    const id = await typed(first, sent, "answered late");
    el("undelivered").replaceChildren();
    const reloaded = make();
    reloaded.restore("sub");
    assert.equal(lines().length, 1);
    const stranger = {endpoint: new Uint8Array(8).fill(9), machine: "BBBBBBBBBBBBBBBBBBBBBB", label: "Other"};
    reloaded.receive(stranger, {...answer, client_msg_id:id});
    assert.equal(lines().length, 1, "another machine's " + answer.op + " is ignored");
    reloaded.receive(host(4), {...answer, client_msg_id:id});
    assert.equal(lines().length, 0, "own machine's " + answer.op + " after a reload");
    assert.equal(storage.get("fuigo-remote-prompts"), "[]", answer.op + " removes the stored prompt");
    reloaded.clear();
  }
});

test("a prompt with images is stored without them and after a reload is shown as not delivered, without Send again", async () => {
  elapsed = 0;
  storage.clear();
  el("undelivered").replaceChildren();
  const sent = [];
  const make = () => new Sessions(async (to, message) => { sent.push([b64(to.endpoint), message]); return true; }, () => {});
  const first = make();
  first.restore("sub");
  const pixels = new Uint8Array(64).fill(7);
  el("images").files = [{type:"image/png", size:pixels.length, arrayBuffer: async () => pixels.buffer}];
  const id = await typed(first, sent, "look at this");
  el("images").files = [];
  assert.ok(prompts(sent).at(-1)[1].images.length === 1, "the image went out with the prompt");
  const stored = storage.get("fuigo-remote-prompts");
  assert.ok(stored.includes(id) && stored.includes("look at this"), "text and id are stored");
  assert.ok(!stored.includes(b64(pixels)) && !stored.includes("data"), "image bytes are never stored");
  el("undelivered").replaceChildren();
  const reloaded = make();
  reloaded.restore("sub");
  assert.equal(lines().length, 1, "shown after the reload");
  const line = lines()[0];
  assert.match(line.textContent, /not delivered/i);
  assert.match(line.children.map(child => typeof child === "string" ? child : child.textContent).join(""), /image.*(gone|not kept|lost)/i);
  assert.equal(line.children.filter(child => child.onclick).length, 0, "no Send again without the image");
  reloaded.receive(host(1), {op:"rows", rows});
  await settle();
  assert.equal(prompts(sent).length, 1, "never sent incomplete");
  reloaded.receive(host(1), {op:"ack", client_msg_id:id});
  assert.equal(lines().length, 0, "a late ack still takes the line away");
  reloaded.clear();
});

test("an ack of push_unregister from a computer reaches the page's retire hook; a malformed one does not", async () => {
  const retired = [];
  const sessions = new Sessions(async () => true, () => {}, (to, id) => retired.push([to.machine, id]));
  const id = b64(new Uint8Array(16).fill(4));
  sessions.receive(host(1), {op:"ack", registration_id:id, action:"push_unregister"});
  sessions.receive(host(1), {op:"ack", registration_id:"short", action:"push_unregister"});
  sessions.receive(host(1), {op:"ack", registration_id:id, action:"push_unregister", extra:1});
  await settle();
  assert.deepEqual(retired, [[host(1).machine, id]]);
});
