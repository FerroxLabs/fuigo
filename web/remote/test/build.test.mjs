import assert from "node:assert/strict";
import {createHash} from "node:crypto";
import {mkdtempSync, readFileSync, readdirSync, rmSync} from "node:fs";
import {join} from "node:path";
import {test} from "node:test";
import {pathToFileURL} from "node:url";
import {build} from "../build.mjs";
import {encOffer} from "./vectors.mjs";

test("release assets reproduce, pin one page origin, omit the test build and fail closed", async () => {
  const temp = mkdtempSync(join(process.env.TMPDIR, "remote-build-test-"));
  const origin = "https://page.release.invalid";
  try {
    const first = build(join(temp, "first"), "release-test", origin);
    const second = build(join(temp, "second"), "release-test", origin);
    assert.equal(first.digest, second.digest);
    assert.equal(createHash("sha256").update(readFileSync(join(temp, "first", first.archive))).digest("hex"), first.digest);
    const files = readdirSync(first.site);
    assert.ok(["_headers","bundle.sha256","index.html","manifest.webmanifest","config.js","sw.js"].every(file => files.includes(file)));
    assert.ok(!files.some(file => /spike|fixture|fake|test/i.test(file)));
    const headers = readFileSync(join(first.site, "_headers"), "utf8");
    for (const header of ["default-src 'none'", "frame-ancestors 'none'", "base-uri 'none'", "form-action 'none'",
      "X-Frame-Options: DENY", "Referrer-Policy: no-referrer"]) assert.ok(headers.includes(header));
    assert.ok(!headers.includes("fixture") && !headers.includes("wss:"));
    const root = pathToFileURL(first.site + "/");
    const pins = await import(new URL("config.js", root));
    assert.equal(pins.pageOrigin, origin);
    for (const name of ["authOrigin","issuer","audience","publicClientKey","relayURL"]) assert.equal(pins[name], "");
    globalThis.location = {origin};
    globalThis.BroadcastChannel = class extends EventTarget { postMessage() {} };
    globalThis.fetch = () => { throw Error("release fetch"); };
    const {configured, relayPins, sendCode} = await import(new URL("auth.js", root));
    const {offer} = await import(new URL("wire.js", root));
    assert.equal(configured(), false);
    await assert.rejects(sendCode("fixture@example.invalid"), /Invalid Remote data/);
    assert.throws(relayPins);
    assert.throws(() => offer(origin + "/#pair=" + encOffer("wss://remote.fixture.invalid/v1/remote/ws").toString("base64url"),
      pins.pageOrigin, pins.relayURL, 1800000000000));
  } finally {
    rmSync(temp, {recursive:true, force:true});
  }
});

test("page headers stop caching and drop unused image sources; the page has no account switch entry", () => {
  const temp = mkdtempSync(join(process.env.TMPDIR, "remote-build-test-"));
  try {
    const built = build(join(temp, "headers"), "release-test", "https://page.release.invalid");
    const headers = readFileSync(join(built.site, "_headers"), "utf8");
    assert.match(headers, /^\/\*\n(?:  .+\n)*  Cache-Control: no-cache\n/);
    assert.ok(!/data:|blob:/.test(headers));
    assert.ok(!readFileSync(join(built.site, "index.html"), "utf8").includes("Switch member account"));
  } finally {
    rmSync(temp, {recursive:true, force:true});
  }
});

test("the machine recovery control is compiled off unless the build turns machines on", async () => {
  const temp = mkdtempSync(join(process.env.TMPDIR, "remote-build-test-"));
  const origin = "https://page.release.invalid";
  const fixture = {authOrigin:"https://auth.fixture.invalid", issuer:"https://auth.fixture.invalid/auth/v1",
    audience:"authenticated", publicClientKey:"fixture-public", relayURL:"wss://remote.fixture.invalid/v1/remote/ws"};
  try {
    const release = build(join(temp, "release"), "release-test", origin);
    assert.equal((await import(new URL("config.js", pathToFileURL(release.site + "/")))).machinePeers, false);
    assert.match(readFileSync(join(release.site, "index.html"), "utf8"), /<button id="unpair-machines" hidden>/);
    globalThis.location = {origin};
    globalThis.BroadcastChannel = class extends EventTarget { postMessage() {} };
    const sent = [];
    globalThis.fetch = async url => { sent.push(url); return new Response(JSON.stringify({peer_pairing_counter:"1"})); };
    const access = {sub:"s", session:"s", expiry:Date.now() / 1000 + 60, token:"a.b.c"};
    for (const [name, machinePeers] of [["off", undefined], ["loose", "true"], ["on", true]]) {
      const site = build(join(temp, name), "release-test", origin, {...fixture, machinePeers}).site;
      const {control} = await import(new URL("auth.js", pathToFileURL(site + "/")));
      if (machinePeers === true) await control("unpair-all-machines", {}, access);
      else assert.throws(() => control("unpair-all-machines", {}, access));
      await control("unpair-all", {}, access).catch(() => undefined);
    }
    // Off and anything but `true`: no request leaves; the phone control still works in every build.
    assert.deepEqual(sent, [
      "https://remote.fixture.invalid/v1/remote/unpair-all", "https://remote.fixture.invalid/v1/remote/unpair-all",
      "https://remote.fixture.invalid/v1/remote/unpair-all-machines", "https://remote.fixture.invalid/v1/remote/unpair-all"]);
  } finally {
    rmSync(temp, {recursive:true, force:true});
  }
});
