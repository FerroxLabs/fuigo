import assert from "node:assert/strict";
import {spawn} from "node:child_process";
import {createHash} from "node:crypto";
import {readFileSync} from "node:fs";
import {createServer} from "node:http";
import {resolve} from "node:path";
import {test} from "node:test";
import {encOffer, endpoint, header, id, responder, u64, wrapped} from "./vectors.mjs";

const site = process.env.REMOTE_TEST_SITE;
const root = new URL(".", import.meta.url);
const h = endpoint("host-e"), zero = Buffer.alloc(8);
const base = bytes => Buffer.from(bytes).toString("base64url");
const relay = "wss://remote.fixture.invalid/v1/remote/ws";
const binary = encOffer(relay);
const machine = createHash("sha256").update(binary.subarray(57,89)).digest().subarray(0,16);
const methods = new Set(["GET", "POST"]);
const type = {html:"text/html",js:"text/javascript",css:"text/css",png:"image/png",sha256:"text/plain",webmanifest:"application/manifest+json"};
const fields = Object.fromEntries(readFileSync(site + "/_headers", "utf8").split("\n").slice(1)
  .filter(line => line.includes(": ")).map(line => [line.trim().split(": ")[0], line.trim().split(": ").slice(1).join(": ")]));

test("installed-page seam in headless WebKit with local members and relay peers", {timeout: 40000}, async () => {
  let stage, ik, kk, sent = 0, received = 0, registered = false;
  let p = endpoint("phone-e"), connections = 0, delivery = 0, tunnels = 0, refused, partial;
  const recoveryFrames = [];
  const tidy = (kind, from, payload) => header(kind, from, p, payload);
  const encode = (response, output) => response.end(JSON.stringify(output));
  const result = (message, position = sent++) => tidy(15, h, kk.seal(wrapped(message, position), position));
  const server = createServer(async (request, response) => {
    try {
      assert.ok(methods.has(request.method));
      const path = request.url;
      if (path === "/framer") {
        response.writeHead(200, {"Content-Type":"text/html"});
        response.end(`<!doctype html><meta charset="utf-8"><iframe></iframe><script>
          const frame = document.querySelector("iframe");
          frame.onload = () => setTimeout(() => {
            document.documentElement.dataset.result = frame.contentDocument?.querySelector("main") ? "fail" : "pass";
          }, 300);
          frame.src = "/";
        </script>`);
        return;
      }
      if (path === "/fake/offer") {
        binary.writeBigUInt64BE(BigInt(Math.floor(Date.now()/1000) + 120), 49);
        return encode(response, {offer:base(binary), machine:base(machine)});
      }
      if (path === "/fake/summary") return encode(response, {connections, delivery});
      if (path === "/fake/start") {
        if (++connections > 1) p = endpoint("retry-e");
        registered = false;
        sent = received = 0;
        partial = undefined;
        const now = Date.now();
        return encode(response, [base(tidy(7, zero, Buffer.concat([u64(now), u64(now + 90000), u64(now + 60000)])))]);
      }
      if (path === "/fake/frame") {
        const parts = [];
        for await (const part of request) parts.push(part);
        const packet = Buffer.concat(parts);
        assert.ok(packet.subarray(1,9).equals(zero));
        const kind = packet[0], to = packet.subarray(9,17), payload = packet.subarray(17);
        if (connections === 2) recoveryFrames.push(kind);
        const message = (peer, nonce) => JSON.parse(peer.open(payload, nonce).subarray(7));
        const reply = (k, bytes) => [base(tidy(k, h, bytes))];
        if (kind === 5) {
          assert.ok(!registered && to.equals(zero));
          registered = true;
          return encode(response, [base(tidy(6, zero, Buffer.concat([Buffer.of(1), h, machine, Buffer.from("\x04Desk")])))]);
        }
        assert.ok(registered && to.equals(h));
        if (kind === 10) {
          assert.ok(payload.subarray(0, 16).equals(id("offer")));
          ik = responder(true, undefined, payload.subarray(16));
          return encode(response, reply(11, Buffer.concat([id("offer"), ik.reply])));
        }
        if (kind === 12) {
          assert.equal(message(ik, 0).op, "hello");
          return encode(response, reply(12, ik.seal(wrapped({op:"paired"}), 0)));
        }
        if (kind === 13) {
          assert.ok(payload.subarray(0,16).equals(ik.device));
          // The first tunnel answer is unusable: the page must try again without a new presence frame.
          if (++tunnels === 1) return encode(response, reply(14, Buffer.alloc(48, 1)));
          kk = responder(false, ik.phone, payload.subarray(16), undefined, connections > 1 ? "retry-h" : "kk-h");
          return encode(response, reply(14, kk.reply));
        }
        if (kind === 15) {
          const part = kk.open(payload, received++);
          if (part[6] === 0) {
            assert.equal(part.readUInt16BE(4), 0);
            partial = part.subarray(7);
            return encode(response, []);
          }
          const complete = partial ? Buffer.concat([partial, part.subarray(7)]) : part.subarray(7);
          partial = undefined;
          const object = JSON.parse(complete);
          if (object.op === "prompt") {
            assert.equal(part.readUInt16BE(4), 1);
            if (connections === 1) {
              refused = object.client_msg_id;
              return encode(response, {close:4000});
            }
            assert.ok(object.client_msg_id === refused, "retry changed the prompt id");
            delivery++;
            return encode(response, [base(result({op:"ack",client_msg_id:object.client_msg_id}))]);
          }
          const next = {
            version: () => [base(result({op:"version", v:1}))],
            list: () => [base(result({op:"rows", rows:[{session:"s",repo:"repo",title:"Work",activity:"NeedsInput",connected:true,owner:true}]}))],
            peek: () => [base(result({op:"transcript",session:"s",items:[{role:"agent",text:"<script>window.injected=true</script>"}]}))],
            presence: () => [], subscribe: () => [], unsubscribe: () => []
          };
          return encode(response, next[object.op]());
        }
        throw Error("Unexpected frame");
      }
      if (path.startsWith("/fake/fail/")) {
        stage ??= decodeURIComponent(path.slice("/fake/fail/".length));
        response.end();
        return;
      }
      if (path === "/fake.js") {
        response.writeHead(200, {...fields, "Content-Type":"text/javascript"});
        response.end(readFileSync(new URL("browser-fake.js", root)));
        return;
      }
      const filename = path === "/" || path === "/offline" || path === "/refused" || path === "/refresh" ? "index.html" : path.slice(1);
      assert.match(filename, /^(?:vendor\/)?[A-Za-z0-9._-]+$/);
      const content = readFileSync(resolve(site, filename));
      response.writeHead(200, {...fields,"Content-Type": type[filename.split(".").at(-1)]});
      response.end(filename === "index.html" ? content.toString().replace("/app.js", "/fake.js") : content);
    } catch {
      stage ??= "fixture route " + (request.url === "/fake/frame" ? "frame" : "request");
      response.writeHead(500);
      response.end();
    }
  });
  const origin = "http://localhost:8765";
  await new Promise((resolveListen, reject) => {
    server.once("error", reject);
    server.listen(8765, resolveListen);
  });
  try {
    for (const path of ["/", "/framer", "/offline", "/refused", "/refresh"]) {
      const browser = spawn("python3", [new URL("webkit.py", root).pathname, origin + path]);
      const code = await new Promise((resolveExit, reject) => {
        browser.once("error", reject);
        browser.once("exit", resolveExit);
      });
      assert.equal(code, 0, path === "/" ? "WebKit fixture stopped at " + (stage ?? "page startup") + " (recovery frame kinds " + recoveryFrames.join(",") + ")" :
        path === "/framer" ? "CSP allowed framing" : path === "/offline" ? "Offline start stopped at " + (stage ?? "page startup") :
        path === "/refused" ? "Refused start stopped at " + (stage ?? "page startup") : "Refresh refusal stopped at " + (stage ?? "page startup"));
    }
  } finally { server.close(); }
});
